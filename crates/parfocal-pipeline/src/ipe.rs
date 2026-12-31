//! The processor for noise, sharpness and tones (IPE) in Titan 170, behind the image
//! processor (IFE). It compares each frame with the one before, so noise averages out.
//! The motion estimator (LRME) tells it what moved between them.
//!
//! Both are converters from memory to memory. The driver is not in mainline yet.

use crate::{
    stock::{
        motion::smaller,
        video::{without_grain, Video, PASSES, TF_RESET},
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
/// The same processor for sizes that it filters without smaller copies.
pub(crate) const SIMPLE: &str = "qcom-icp-ipe";
const ESTIMATOR: &str = "qcom-lrme";
const PAGE: u32 = 4096;
const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));

/// A picture size that the processor has a program for, with the smaller copies that the
/// image processor stores behind the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Program {
    /// Of its input.
    pub size: (u32, u32),
    /// Of its output, which can have a few more lines, without meaning. If it is wider than
    /// the input, the processor cuts the input to its shape and enlarges that.
    pub output: (u32, u32),
    /// Bytes of a line to ask for, or 0 to leave it to the driver.
    stride: u32,
    /// Bytes of the copies with a quarter and a sixteenth of the width. Without them the
    /// processor compares with its last picture as it lies, whatever moved.
    copies: [u32; 2],
    /// The copy in which the estimator looks for motion, and its size in pixels.
    compared: (usize, (u32, u32)),
}

const PREVIEW: Program = Program { compared: (0, (360, 270)), ..Program::copied((1440, 1080), (1440, 1080)) };
const VIDEO: Program = Program::copied((1920, 1088), (1920, 1088));
const UHD: Program = Program::copied((3840, 2176), (3840, 2176));
/// For sensors with too few columns, like the original.
const UHD_ENLARGED: Program = Program::copied((3264, 2160), (3840, 2176));
/// What the Pixel 4a's driver has programs for, and whether those use the smaller copies.
const WHOLE: [((u32, u32), bool); 7] = [
    ((1440, 1080), false),
    ((1920, 1080), true),
    ((2016, 1136), true),
    ((2016, 1512), false),
    ((3264, 2448), false),
    ((4032, 2272), true),
    ((4032, 3024), false),
];

/// Sizes with programs of their own, which keep the whole width of the sensor. A library that steadies
/// videos knows the lens only by that, and the other programs cut off a little. These are the sizes
/// that the library of the Galaxy A52 wants for its clips, with two more lines at the top and bottom
/// of the largest one.
pub const WHOLE_WIDTH: [(u32, u32); 6] =
    [(2400, 1352), (3264, 1840), (2304, 1296), (1536, 864), (1728, 1728), (2880, 1296)];

impl Program {
    /// One that compares pictures by the smallest copy, with the driver's usual stride.
    const fn copied(size: (u32, u32), output: (u32, u32)) -> Self {
        let quarter = smaller(size);
        let sixteenth = smaller(quarter);
        // Four bytes for each column hold two lines.
        const fn bytes((width, height): (u32, u32)) -> u32 {
            (4 * width).next_multiple_of(192) * (height / 2).next_multiple_of(4)
        }
        Self { size, output, stride: 0, copies: [bytes(quarter), bytes(sixteenth)], compared: (1, sixteenth) }
    }

    /// The smallest that needs no enlarging after it, for a sensor with so many columns. None has
    /// the shape of a picture that is narrower than all of them, and it would lose lines.
    pub fn covering(size: (u32, u32), columns: u32) -> Option<Self> {
        let fits = |p: &Self| {
            let narrow = p.output.0 * size.1 <= size.0 * p.output.1;
            narrow && p.output.0 >= size.0 && p.output.1 >= size.1 && p.size.0 <= columns
        };
        if WHOLE_WIDTH.contains(&size) {
            return Some(Self::copied(size, size)).filter(fits);
        }
        [PREVIEW, VIDEO, UHD, UHD_ENLARGED].into_iter().find(fits)
    }

    /// The same for an image processor that can only shrink its whole readout.
    pub fn of_whole(readout: (u32, u32), size: (u32, u32)) -> Option<Self> {
        let fits = |own: (u32, u32)| {
            own.0 * readout.1 == own.1 * readout.0 && own.0 <= readout.0 && own.0 >= size.0 && own.1 >= size.1
        };
        let (size, copied) = WHOLE.into_iter().find(|(own, _)| fits(*own))?;
        let program = Self { stride: size.0, ..Self::copied(size, size) };
        Some(if copied { program } else { Self { copies: [0; 2], ..program } })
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
        if self.simple() {
            return self.picture();
        }
        self.offsets()[1] + self.copies[1]
    }

    fn simple(&self) -> bool {
        self.copies == [0; 2]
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
    /// What moved since that frame, or nothing to go by. No vectors, if nobody looked.
    Known(Option<(u32, Vec<u8>)>),
}

struct Estimator {
    converter: Converter,
    /// With its content's length, which is less than whole pages.
    vectors: (DmaBuf, u32),
}

pub(crate) struct Ipe {
    program: Program,
    processor: Converter,
    /// Only for programs with smaller copies of the picture.
    estimator: Option<Estimator>,
    settings: Video,
    /// The image processor's buffers, and the two copies of the picture in each.
    inputs: Vec<(DmaBuf, [DmaBuf; 2])>,
    outputs: Vec<DmaBuf>,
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
    pub fn open(program: Program, tree: Tree, fps: u32) -> Result<(Self, PixelFormat)> {
        let settings = Video::new(tree, program.size, if program.simple() { 1 } else { PASSES }, fps)?;
        let name = if program.simple() { SIMPLE } else { PROCESSOR };
        let (processor, [input, output]) = converter(name, program.size, FourCc(0), program.stride)?;
        let sizes = [program.picture(), program.copies[0], program.copies[1]];
        let fits = (input.width, input.height) == program.size
            && input.sizes == sizes[..if program.simple() { 1 } else { 3 }]
            && output.width == program.output.0
            && output.height >= program.output.1
            && output.sizes == [output.stride * output.height * 3 / 2];
        if !fits {
            return Err(Error::Unsupported(format!("unknown formats {input:?} {output:?}")));
        }
        let mut estimator = None;
        if !program.simple() {
            let (converter, [pair, vectors]) = converter(ESTIMATOR, program.compared.1, FourCc(0), 0)?;
            if pair.sizes != [program.copies[program.compared.0]; 2] || vectors.sizes.len() != 1 {
                return Err(Error::Unsupported(format!("unknown formats {pair:?} {vectors:?}")));
            }
            let size = vectors.sizes[0];
            estimator = Some(Estimator { converter, vectors: (DmaBuf::allocate(size as usize)?, size) });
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
        // A program without copies never looks at theirs.
        let memory = |size: u32| DmaBuf::allocate(size.max(1) as usize);
        let [quarter, sixteenth] = self.program.copies;
        for input in inputs {
            self.inputs.push((input.try_clone()?, [memory(quarter)?, memory(sixteenth)?]));
        }
        for _ in 0..outputs {
            self.outputs.push(memory(self.size)?);
        }
        self.processor.start(inputs.len() as u32, outputs)?;
        if let Some(estimator) = &mut self.estimator {
            estimator.converter.start(inputs.len() as u32, 1)?;
        }
        Ok(())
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
        let estimator = self.estimator.iter().map(|e| &e.converter);
        [&self.processor].into_iter().chain(estimator).filter(|c| c.busy()).map(|c| c.as_fd())
    }

    /// Move all jobs along. Call it again until it returns nothing.
    pub fn advance(&mut self) -> Result<Option<Done>> {
        if let Some(estimator) = &mut self.estimator {
            if let Some(good) = estimator.converter.finish()? {
                for job in &mut self.jobs {
                    if let Motion::Estimating(since) = job.motion {
                        let (buffer, size) = &estimator.vectors;
                        // SAFETY: the estimator is done and gets the buffer again only in `estimate`.
                        let vectors = unsafe { buffer.map()? }[..*size as usize].to_vec();
                        job.motion = Motion::Known(good.then_some((since, vectors)));
                    }
                }
            }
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

    /// Put the copies of the next frame in place and look for motion in it.
    ///
    /// The copies stay in the memory that belongs to the frame's buffer. They are replaced
    /// when the buffer comes back with a new frame. By then the processor is done with the
    /// old one, and so is the estimator, because it is idle here.
    fn estimate(&mut self) -> Result<()> {
        let Some(estimator) = &mut self.estimator else {
            for job in self.jobs.iter_mut().filter(|j| matches!(j.motion, Motion::Waiting)) {
                let before = self.last.replace((job.frame.index, job.frame.sequence)).filter(|_| !job.cut);
                job.motion = Motion::Known(before.map(|(_, since)| (since, vec![])));
            }
            return Ok(());
        };
        if estimator.converter.busy() {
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
            let vectors = [(&estimator.vectors.0, estimator.vectors.1)];
            estimator.converter.run((index, &pair), (0, &vectors), job.frame.timestamp_ns)?;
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
        if !self.program.simple() {
            // The driver refuses frames with grain in these programs. Stock has some in the
            // videos of the Galaxy A52's ultra-wide camera.
            without_grain(&mut controls);
        }
        let controls: Vec<_> = controls.iter().map(|(id, data)| (*id, &data[..])).collect();
        self.processor.set_controls(&controls)?;
        let (picture, copies) = &self.inputs[frame.index as usize];
        let input = [
            (picture, self.program.picture()),
            (&copies[0], self.program.copies[0]),
            (&copies[1], self.program.copies[1]),
        ];
        let input = &input[..if self.program.simple() { 1 } else { 3 }];
        let output = [(&self.outputs[target as usize], self.size)];
        self.processor.run((frame.index, input), (target, &output), frame.timestamp_ns)?;
        self.free.pop_front();
        self.target = target;
        Ok(())
    }
}

/// A format that leaves all else to the driver.
pub(crate) fn unpadded((width, height): (u32, u32), fourcc: FourCc) -> PixelFormat {
    PixelFormat { width, height, fourcc, stride: 0, size: 0 }
}

/// Open the converter with this name for an input of this size and format. A stride of 0
/// leaves that to the driver.
pub(crate) fn converter(name: &str, size: (u32, u32), fourcc: FourCc, stride: u32) -> Result<(Converter, [Planes; 2])> {
    Ok(Converter::open(&existing(name)?, Some(PixelFormat { stride, ..unpadded(size, fourcc) }), None)?)
}

pub(crate) fn existing(name: &str) -> Result<PathBuf> {
    node(name).ok_or_else(|| Error::Unsupported(format!("no video node is called {name}")))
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
        let chosen = |w, h| Program::covering((w, h), 4624).map(|p| p.size);
        assert_eq!(chosen(640, 480), Some((1440, 1080)));
        assert_eq!(chosen(1440, 1080), Some((1440, 1080)));
        assert_eq!(chosen(1920, 1080), Some((1920, 1088)));
        assert_eq!((chosen(3840, 2176), chosen(4096, 3072)), (Some((3840, 2176)), None));
        assert_eq!((chosen(2432, 1088), chosen(1536, 1440)), (Some((3840, 2176)), None));
        assert_eq!(WHOLE_WIDTH.map(|(w, h)| chosen(w, h)), WHOLE_WIDTH.map(Some));
        // As the driver counts them.
        let copies = WHOLE_WIDTH.map(|size| Program::copied(size, size).copies);
        let [quarters, sixteenths] = [0, 1].map(|i| copies.map(|c| c[i]));
        assert_eq!(quarters, [2496 * 172, 3264 * 232, 2304 * 164, 1536 * 108, 1728 * 216, 2880 * 164]);
        assert_eq!(sixteenths, [768 * 44, 960 * 60, 576 * 44, 384 * 28, 576 * 56, 768 * 44]);
        let narrow = |columns| Program::covering((3840, 2176), columns).map(|p| (p.size, p.output));
        assert_eq!((narrow(3264), narrow(2576)), (Some(((3264, 2160), (3840, 2176))), None));
        // What the driver of the image processor wants for a picture with its copies.
        assert_eq!((PREVIEW.room(), VIDEO.room()), (2_557_440, 3_416_320));
    }

    #[test]
    fn copies_have_the_sizes_of_the_driver() {
        assert_eq!((PREVIEW.copies, VIDEO.copies), ([1536 * 136, 384 * 36], [1920 * 136, 576 * 36]));
        assert_eq!((UHD.copies, UHD.compared), ([3840 * 272, 960 * 68], (1, (240, 136))));
        assert_eq!((UHD_ENLARGED.copies, UHD_ENLARGED.compared), ([3264 * 272, 960 * 68], (1, (204, 136))));
        assert_eq!((UHD.offsets(), UHD_ENLARGED.offsets()), ([12_533_760, 13_578_240], [10_575_872, 11_464_704]));
    }

    #[test]
    fn programs_for_a_whole_readout_keep_its_shape() {
        let chosen = |readout, size| Program::of_whole(readout, size).map(|p| (p.size, p.simple()));
        assert_eq!(chosen((2016, 1512), (640, 480)), Some(((1440, 1080), true)));
        assert_eq!(chosen((4032, 3024), (1600, 1200)), Some(((2016, 1512), true)));
        assert_eq!(chosen((2016, 1136), (1920, 1080)), Some(((2016, 1136), false)));
        assert_eq!(chosen((3264, 2448), (1920, 1080)), Some(((2016, 1512), true)));
        assert_eq!(chosen((2016, 1512), (3264, 2448)), None);
        // The rule for the copies gives the sizes of the Galaxy A52's programs, too.
        let hd = Program::of_whole((1920, 1080), (1920, 1080)).unwrap();
        assert_eq!((hd.copies, hd.compared), (VIDEO.copies, VIDEO.compared));
        assert_eq!(Program::of_whole((2016, 1136), (2016, 1136)).unwrap().compared.1, (126, 72));
    }
}
