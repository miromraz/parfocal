//! Photos from raw frames that the caller has: from a stream for photos, or from beside a
//! preview or a recording. The processors take jobs of several programs in turn, so this runs
//! beside a stream.

use crate::{
    helper::Helper,
    ipe::existing,
    photo::{check, processors, rehearse, send, DEVELOPER, FINISHER, NV12, PYRAMID},
    stock::{bps::bps, merged, still::still, video::Controls, Picture, Shot, Tree},
    titan170::shot,
    Error, IspSettings, Result,
};
use parfocal_v4l2::{Converter, DmaBuf, FourCc, PixelFormat};
use std::{
    fs,
    os::fd::{AsFd, AsRawFd},
    time::Duration,
};

/// How to make a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// From the last of the raw frames.
    Single,
    /// From 3 to 5 raw frames with the same exposure, which has less noise. The first of them
    /// decides what the photo shows, or the last one for a camera whose frames are from before
    /// the shutter. If anything fails, that one becomes a single photo.
    Merged,
}

/// The longest time for a job, which takes 0.1 s. The driver itself gives up earlier.
const PATIENCE: Duration = Duration::from_secs(3);
/// Free memory that merging needs, in kB. Its buffers take about half of it.
const MEMORY: u64 = 380_000;

/// Node for the jobs that mix two pictures.
const MERGER: &str = "qcom-icp-ipe-mfnr";
const fn code(name: &[u8; 4]) -> FourCc {
    FourCc(u32::from_le_bytes(*name))
}
// Formats that only the processors know, and which say what job to do.
/// The pyramid, and a small copy of the brightness to find out what moved.
const COMPARED: FourCc = code(b"QBPR");
/// The average with 10 bits, in full size and with a quarter of the width.
const AVERAGE: FourCc = code(b"QMAV");
const QUARTER: FourCc = code(b"QMD4");
/// The same with a sixteenth and a 64th of the width.
const SMALLER: FourCc = code(b"QMDS");
/// All sizes of the average, then those of a new frame.
const PAIR: FourCc = code(b"QMPA");
/// The finished average.
const MERGED: FourCc = code(b"QMMG");

pub struct Developer {
    tree: Tree,
    merged: Option<Tree>,
    raw: PixelFormat,
    picture: Picture,
    /// How many times wider the photos are than the raw frames.
    scale: u32,
}

/// Whether the light is enough for a raw frame with all pixels of a sensor that has four of
/// them for each colour filter. The original takes a normal photo in less light and enlarges
/// it. `tuning` is the content of `NAME-photo-full.tree`.
pub fn enough_light(tuning: &[u8], settings: &IspSettings) -> Result<bool> {
    let tree = Tree::parse(tuning)?;
    let limit = |name: &str| tree.member(name).map(Tree::number).transpose();
    let shot = shot(settings);
    // The gains that `shot` moved into the white balance count, too.
    let gain = shot.gain * f64::from(settings.digital_gain);
    Ok(limit("below_lux")?.is_none_or(|v| shot.lux < v) && limit("below_gain")?.is_none_or(|v| gain < v))
}

impl Developer {
    /// `tuning` is the content of `NAME-photo.tree`, and `merged` that of
    /// `NAME-photo-merged.tree`, without which all photos are single ones. `raw` describes the
    /// frames. Returns the format of the photos, too.
    pub fn open(tuning: &[u8], merged: Option<&[u8]>, raw: PixelFormat) -> Result<(Self, PixelFormat)> {
        let tree = Tree::parse(tuning)?;
        let merged = merged.map(Tree::parse).transpose()?;
        let (_, _, developed, format) = processors(raw, 1)?;
        let picture = Picture { width: raw.width, height: raw.height, passes: developed.len() };
        rehearse(&tree, picture)?;
        Ok((Self { tree, merged, raw, picture, scale: 1 }, format))
    }

    /// Make photos of twice the width and height from now on. Returns their format.
    pub fn enlarge(&mut self) -> Result<PixelFormat> {
        let (.., format) = processors(self.raw, 2)?;
        self.scale = 2;
        Ok(format)
    }

    /// Make a photo from raw frames, oldest first, each with the settings that it was taken
    /// with. This blocks until the photo is finished. All other memory is free again then.
    pub fn make(&mut self, frames: &[(&DmaBuf, IspSettings)], kind: Kind) -> Result<DmaBuf> {
        let mut frames: Vec<_> = frames.iter().map(|(raw, settings)| (*raw, shot(settings))).collect();
        let newest_first = self.merged.as_ref().is_some_and(|tree| tree.member("newest_first").is_some());
        if kind == Kind::Single || newest_first {
            frames.reverse();
        }
        let (raw, light) = frames.first().ok_or_else(|| Error::Unsupported("a photo without a frame".into()))?;
        if kind == Kind::Merged {
            match self.merge(&frames) {
                Ok(photo) => return Ok(photo),
                Err(e) => eprintln!("a photo of one frame instead of {}: {e}", frames.len()),
            }
        }
        self.single(raw, light)
    }

    fn single(&self, raw: &DmaBuf, shot: &Shot) -> Result<DmaBuf> {
        let (developer, finisher, developed, format) = processors(self.raw, self.scale)?;
        let developed = allocate(&developed)?;
        let photo = allocate(&[format.size])?;
        Step::new(developer, DEVELOPER)?.run(&bps(&self.tree, shot)?, &[self.whole(raw)], &parts(&developed))?;
        let controls = still(&self.tree, shot, self.picture)?;
        Step::new(finisher, FINISHER)?.run(&controls, &parts(&developed), &parts(&photo))?;
        only(photo)
    }

    /// A raw frame, with the bytes that count.
    fn whole<'a>(&self, raw: &'a DmaBuf) -> (&'a DmaBuf, u32) {
        (raw, self.raw.stride * self.raw.height)
    }

    fn merge(&self, frames: &[(&DmaBuf, Shot)]) -> Result<DmaBuf> {
        let tree = self.merged.as_ref().ok_or_else(|| Error::Unsupported("no tuning for merged photos".into()))?;
        if !(3..=5).contains(&frames.len()) {
            return Err(Error::Unsupported(format!("{} frames do not merge", frames.len())));
        }
        if available() < MEMORY {
            return Err(Error::Unsupported("too little free memory".into()));
        }
        let (count, picture) = (frames.len() as u32, self.picture);
        let mut helper = Helper::connect()?;
        let small = merged::registration(picture);
        let raws: Vec<_> = frames.iter().map(|(raw, _)| *raw).collect();
        // Each frame has its own settings, and the merged picture gets those of the last one.
        let (first, last) = (&frames[0].1, &frames[frames.len() - 1].1);
        let settings = |job: Job| {
            Ok(match job {
                Job::Develop(i) => merged::raw(tree, &frames[i].1, frames[i].1.contrast)?,
                Job::Prefilter => merged::prefilter(tree, first, count, picture)?,
                Job::Mix(i, warp) => merged::merge(tree, &frames[i].1, (i as u32, count), &warp, picture)?,
                Job::Clean => merged::clean(tree, last)?,
                Job::Finish => merged::finish(tree, last, picture)?,
            })
        };
        self.jobs(&raws, settings, |first, next| helper.align([first, next], small))
    }

    /// Merge the frames. The first one decides what the photo shows.
    fn jobs(
        &self,
        raws: &[&DmaBuf],
        settings: impl Fn(Job) -> Result<Controls>,
        mut align: impl FnMut(&DmaBuf, &DmaBuf) -> Result<[f32; 9]>,
    ) -> Result<DmaBuf> {
        let size = (self.raw.width, self.raw.height);
        let large = (self.scale * size.0, self.scale * size.1);
        let step = |node, name, input, output| Step::open(node, name, (size, input), (size, output));
        // The node that only newer drivers have goes first.
        let (mut prefilter, pyramid, average) = step(MERGER, "prefilter", PYRAMID, AVERAGE)?;
        let (mut shrink, quarter, smaller) = step(MERGER, "shrink", QUARTER, SMALLER)?;
        let (mut mix, pair, mixed) = step(MERGER, "mix", PAIR, AVERAGE)?;
        let (mut mix_last, last_pair, merged) = step(MERGER, "last mix", PAIR, MERGED)?;
        let (mut develop, raw, compared) = step(DEVELOPER, "develop", self.raw.fourcc, COMPARED)?;
        let (mut clean, to_clean, cleaned) = step(DEVELOPER, "clean", MERGED, PYRAMID)?;
        let (mut finish, to_finish, photo) = Step::open(FINISHER, "finish", (size, PYRAMID), (large, NV12))?;

        // What one job writes, the next has to read the same way.
        let small = merged::registration(self.picture);
        let fits = raw == [self.raw.stride * self.raw.height]
            && compared == [&pyramid[..], &[small.0 * small.1 * 3 / 2]].concat()
            && average.get(1..) == Some(&quarter[..])
            && pair == [&average[..], &smaller, &pyramid].concat()
            && (&mixed, &last_pair, &to_clean, &cleaned, &to_finish) == (&average, &pair, &merged, &pyramid, &pyramid);
        if !fits {
            return Err(Error::Unsupported(format!(
                "the jobs of a merged photo do not fit: {raw:?} {compared:?} {average:?} {pair:?} {merged:?}"
            )));
        }

        let pyramid = allocate(&pyramid)?;
        // Of the first frame and of the one that is added.
        let small_copies = allocate(&[compared[4]; 2])?;
        // Each step reads one of them and writes the other.
        let averages = [allocate(&average)?, allocate(&average)?];
        let (smaller, merged, photo) = (allocate(&smaller)?, allocate(&merged)?, allocate(&photo)?);
        let developed = |copy: usize| [parts(&pyramid), parts(&small_copies[copy..=copy])].concat();

        develop.run(&settings(Job::Develop(0))?, &[self.whole(raws[0])], &developed(0))?;
        prefilter.run(&settings(Job::Prefilter)?, &parts(&pyramid), &parts(&averages[0]))?;
        for (i, raw) in raws.iter().enumerate().skip(1) {
            let (old, new) = (&averages[(i - 1) % 2], &averages[i % 2]);
            // These two do not depend on each other, and different processors do them.
            shrink.start(&vec![], &parts(&old[1..]), &parts(&smaller))?;
            develop.run(&settings(Job::Develop(i))?, &[self.whole(raw)], &developed(1))?;
            shrink.wait()?;
            let warp = align(&small_copies[0].0, &small_copies[1].0)?;
            let controls = settings(Job::Mix(i, warp))?;
            let pair = [parts(old), parts(&smaller), parts(&pyramid)].concat();
            if i + 1 == raws.len() {
                mix_last.run(&controls, &pair, &parts(&merged))?;
            } else {
                mix.run(&controls, &pair, &parts(new))?;
            }
        }
        clean.run(&settings(Job::Clean)?, &parts(&merged), &parts(&pyramid))?;
        finish.run(&settings(Job::Finish)?, &parts(&pyramid), &parts(&photo))?;
        only(photo)
    }
}

/// What needs settings in a merged photo. The numbers are those of the frames, and the matrix
/// says where one shows a point of the first.
#[derive(Debug, Clone, Copy)]
enum Job {
    Develop(usize),
    Prefilter,
    Mix(usize, [f32; 9]),
    Clean,
    Finish,
}

/// Memory that programs can still get, in kB. Unknown is none.
fn available() -> u64 {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let line = info.lines().find_map(|line| line.strip_prefix("MemAvailable:"));
    line.and_then(|v| v.trim().trim_end_matches(" kB").parse().ok()).unwrap_or(0)
}

/// Memory with the bytes that count of it.
type Memory = Vec<(DmaBuf, u32)>;

fn allocate(sizes: &[u32]) -> Result<Memory> {
    sizes.iter().map(|size| Ok((DmaBuf::allocate(*size as usize)?, *size))).collect()
}

fn parts(memory: &[(DmaBuf, u32)]) -> Vec<(&DmaBuf, u32)> {
    memory.iter().map(|(buffer, size)| (buffer, *size)).collect()
}

fn only(memory: Memory) -> Result<DmaBuf> {
    let photo = memory.into_iter().next().map(|(buffer, _)| buffer);
    photo.ok_or_else(|| Error::Unsupported("a photo without a memory plane".into()))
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

    /// Returns the bytes of each memory plane of the input and of the output, too.
    fn open(
        node: &str,
        name: &'static str,
        input: ((u32, u32), FourCc),
        output: ((u32, u32), FourCc),
    ) -> Result<(Self, Vec<u32>, Vec<u32>)> {
        let wanted = [input, output].map(|((width, height), format)| Some((width, height, format)));
        let (converter, formats) = Converter::open(&existing(node)?, wanted[0], wanted[1])?;
        if formats.iter().zip(wanted).any(|(f, wanted)| Some((f.width, f.height, f.fourcc)) != wanted) {
            return Err(Error::Unsupported(format!("{node} does not {name}: {formats:?}")));
        }
        let [input, output] = formats.map(|f| f.sizes);
        Ok((Self::new(converter, name)?, input, output))
    }

    /// Do a job and wait for its end.
    fn run(&mut self, controls: &Controls, from: &[(&DmaBuf, u32)], to: &[(&DmaBuf, u32)]) -> Result<()> {
        self.start(controls, from, to)?;
        self.wait()
    }

    fn start(&mut self, controls: &Controls, from: &[(&DmaBuf, u32)], to: &[(&DmaBuf, u32)]) -> Result<()> {
        if !controls.is_empty() {
            send(&self.converter, controls)?;
        }
        Ok(self.converter.run((0, from), (0, to), 0)?)
    }

    fn wait(&mut self) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, path::Path};

    /// The original's raw frames through our settings, for the check in `replay.sh` of the
    /// private tools. The lens shading is the recorded one, because the original changes it
    /// from frame to frame, by statistics that the recording lacks.
    #[test]
    #[ignore = "needs a phone with the photo processors of Titan 170, and a recorded photo"]
    fn develops_a_recorded_photo() {
        const SHADING: u32 = 0x0098_0900 + 0x1340 + 8;
        let root = env::var("PARFOCAL_REPLAY").expect("PARFOCAL_REPLAY has to name the recording");
        let read = |name: &str| fs::read(Path::new(&root).join(name)).unwrap();
        let fourcc = parfocal_v4l2::BayerOrder::GRBG.packed();
        let raw = PixelFormat { width: 4624, height: 3468, fourcc, stride: 5792, size: 5792 * 3468 };
        let (developer, _) = Developer::open(&read("photo.tree"), Some(&read("merged.tree")), raw).unwrap();
        let tree = developer.merged.as_ref().unwrap();

        let shots = String::from_utf8(read("shots")).unwrap();
        let mut warps = vec![];
        let lights: Vec<_> = shots
            .lines()
            .map(|line| {
                let numbers: Vec<f64> = line.split(' ').map(|v| v.parse().unwrap()).collect();
                let [_, gain, lux, temperature_k, contrast, exposures, digital_gain, r, g, b, ref rest @ ..] =
                    numbers[..]
                else {
                    panic!("short line")
                };
                warps = rest.chunks(9).map(|w| std::array::from_fn(|i| w[i] as f32)).collect::<Vec<[f32; 9]>>();
                (Shot { gain, lux, temperature_k, contrast, digital_gain, white_balance: [r, g, b] }, exposures)
            })
            .collect();
        let raws: Vec<DmaBuf> = (0..lights.len())
            .map(|i| {
                let data = read(&format!("{i}.raw"));
                let buffer = DmaBuf::allocate(data.len()).unwrap();
                // SAFETY: nothing uses the buffer yet.
                unsafe { buffer.write(&data).unwrap() };
                buffer
            })
            .collect();

        let count = lights.len() as u32;
        let last = &lights[lights.len() - 1].0;
        let settings = |job: Job| {
            Ok(match job {
                Job::Develop(i) => {
                    let mut controls = merged::raw(tree, &lights[i].0, lights[i].1)?;
                    let shading = controls.iter_mut().find(|c| c.0 == SHADING).unwrap();
                    let recorded = read(&format!("{i}.shading"));
                    assert_eq!(shading.1.len(), recorded.len());
                    shading.1 = recorded;
                    controls
                }
                Job::Prefilter => merged::prefilter(tree, &lights[0].0, count, developer.picture)?,
                Job::Mix(i, warp) => merged::merge(tree, &lights[i].0, (i as u32, count), &warp, developer.picture)?,
                Job::Clean => merged::clean(tree, last)?,
                Job::Finish => merged::finish(tree, last, developer.picture)?,
            })
        };
        let mut helper = Helper::connect().unwrap();
        let mut recorded = warps.iter();
        let align = |first: &DmaBuf, next: &DmaBuf| {
            let warp = helper.align([first, next], merged::registration(developer.picture))?;
            assert_eq!(Some(&warp), recorded.next(), "the alignment");
            Ok(warp)
        };
        let raws: Vec<&DmaBuf> = raws.iter().collect();
        let photo = developer.jobs(&raws, settings, align).unwrap();
        // SAFETY: the jobs are finished.
        fs::write(Path::new(&root).join("photo.nv12"), &*unsafe { photo.map().unwrap() }).unwrap();
    }
}
