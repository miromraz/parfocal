//! Photos from raw frames that the caller has, beside a stream.

use crate::{
    choice::Plan,
    hdr::widen,
    helper::{Helper, Light},
    ipe::{existing, unpadded},
    merge::{merge, Frame, Layout, WHITE},
    photo::{check, processors, raw_shot, rehearse, send, DEVELOPER, FINISHER, NV12, PYRAMID},
    stock::{
        bps::{bps, change_shading, shading_mesh},
        lens::Lens,
        merged,
        still::still,
        video::Controls,
        Picture, Shot, Tree,
    },
    titan170::shot,
    Error, IspSettings, Result, ShadingMesh,
};
use parfocal_3a::Processor;
use parfocal_v4l2::{BayerOrder, Converter, DmaBuf, FourCc, PixelFormat};
use std::{
    fs,
    os::fd::{AsFd, AsRawFd},
    thread,
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Single,
    /// From 3 to 5 raw frames with the same exposure. The first decides what the photo shows,
    /// or the last one if they are from before the shutter.
    Merged,
    Hdr,
    /// `Hdr` with another library, for dark scenes.
    LowLightHdr,
    Night,
}

/// A job takes 0.1 s, and the driver itself gives up earlier.
const PATIENCE: Duration = Duration::from_secs(3);
/// Free memory that merging needs, in kB. Its buffers take about half of it.
const MEMORY: u64 = 380_000;
/// The same for the manufacturer's libraries, the night's with this for each frame. Their peaks
/// were measured on a PC.
const HDR_MEMORY: u64 = 580_000;
const NIGHT_MEMORY: (u64, u64) = (450_000, 34_000);
/// The same for our own merging.
const OWN_MEMORY: u64 = 250_000;
/// Frames with up to so many times more or less light merge, see docs/own-tuning.md.
const SIMILAR: f64 = 2.0;
/// The library for the night never ends with fewer than 5 frames.
const NIGHT_FRAMES: std::ops::RangeInclusive<usize> = 6..=12;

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
const PAIR: FourCc = code(b"QMPA");
const MERGED: FourCc = code(b"QMMG");

pub struct Developer {
    tree: Tree,
    merged: Option<Tree>,
    lens: Option<Lens>,
    raw: PixelFormat,
    missing: usize,
    picture: Picture,
    format: PixelFormat,
    scale: u32,
    /// Left, top, width and height as fractions of the photo. High dynamic range gets light for them.
    pub faces: Vec<[f64; 4]>,
    /// What the sensor's noise is, to merge frames without the manufacturer's programs.
    pub noise: Option<Processor>,
}

pub struct Made {
    pub picture: DmaBuf,
    pub kind: Kind,
    pub frames: usize,
}

#[derive(Clone, Copy)]
struct Raw<'a> {
    buffer: &'a DmaBuf,
    shot: Shot,
    exposure_ns: f64,
    gain: f32,
    black: f32,
    shading: Option<&'a [f32]>,
}

impl Raw<'_> {
    fn light(&self) -> f64 {
        self.exposure_ns * f64::from(self.gain)
    }

    fn shaded(&self, mut controls: Controls) -> Controls {
        if let Some(gains) = self.shading {
            change_shading(&mut controls, gains);
        }
        controls
    }
}

/// For a sensor with four pixels per colour filter. `tuning` is `NAME-photo-full.tree`.
pub fn enough_light(tuning: &[u8], settings: &IspSettings) -> Result<bool> {
    let tree = Tree::parse(tuning)?;
    let limit = |name: &str| tree.member(name).map(Tree::number).transpose();
    let shot = shot(settings);
    let gain = shot.gain * f64::from(settings.digital_gain);
    Ok(limit("below_lux")?.is_none_or(|v| shot.lux < v) && limit("below_gain")?.is_none_or(|v| gain < v))
}

// A stuck helper may still occupy one of the two service slots. Leave the other for the next photo.
fn fallback<T>(result: Result<T>, other: impl FnOnce(Error) -> Result<T>) -> Result<T> {
    match result {
        Err(Error::HelperTimeout(_)) | Ok(_) => result,
        Err(e) => other(e),
    }
}

impl Developer {
    /// `tuning` is `NAME-photo.tree`, and `merged` is `NAME-photo-merged.tree`.
    pub fn open(tuning: &[u8], merged: Option<&[u8]>, raw: PixelFormat) -> Result<(Self, PixelFormat)> {
        let tree = Tree::parse(tuning)?;
        let merged = merged.map(Tree::parse).transpose()?;
        // The processors only know all lines of the sensor, and a readout for videos has fewer.
        let whole = PixelFormat { height: raw.width * 3 / 4, ..raw };
        let (raw, missing, (_, _, _, picture, format)) = match processors(raw, 1) {
            Err(_) if whole.height > raw.height => (whole, (whole.height - raw.height) / 2, processors(whole, 1)?),
            found => (raw, 0, found?),
        };
        rehearse(&tree, picture)?;
        let lens = Lens::new(&tree)?;
        let missing = missing as usize;
        let developer =
            Self { tree, merged, lens, raw, missing, picture, format, scale: 1, faces: vec![], noise: None };
        let format = developer.photo();
        Ok((developer, format))
    }

    pub fn enlarge(&mut self) -> Result<PixelFormat> {
        (.., self.format) = processors(self.raw, 2)?;
        self.scale = 2;
        Ok(self.photo())
    }

    fn photo(&self) -> PixelFormat {
        let height = self.format.height - 2 * self.scale * self.missing as u32;
        PixelFormat { height, size: self.format.stride * height * 3 / 2, ..self.format }
    }

    /// Other gains can come back in [`IspSettings::shading_gains`].
    pub fn shading_mesh(&self, settings: &IspSettings) -> Result<ShadingMesh> {
        Ok(shading_mesh(&self.tree, &shot(settings))?)
    }

    pub fn lines(&self) -> u32 {
        self.raw.height
    }

    /// Can fall back to fewer frames. Blocks until the photo is finished.
    pub fn make(&mut self, frames: &[(&DmaBuf, IspSettings)], plan: &Plan) -> Result<Made> {
        if self.missing == 0 {
            return self.straight(frames, plan);
        }
        let (stride, lines) = (self.raw.stride as usize, self.raw.height as usize - 2 * self.missing);
        let taller = frames.iter().map(|(raw, _)| change(raw, |all| pad(&all[..stride * lines], stride, self.missing)));
        let taller = taller.collect::<Result<Vec<_>>>()?;
        let frames: Vec<_> = taller.iter().zip(frames).map(|(raw, (_, settings))| (raw, *settings)).collect();
        let made = self.straight(&frames, plan)?;
        let (stride, height) = (self.format.stride as usize, self.format.height as usize);
        let missing = self.missing * self.scale as usize;
        Ok(Made { picture: change(&made.picture, |all| cut(all, stride, height, missing))?, ..made })
    }

    fn straight(&self, frames: &[(&DmaBuf, IspSettings)], plan: &Plan) -> Result<Made> {
        let made = self.develop(frames, plan)?;
        let Some(lens) = &self.lens else { return Ok(made) };
        let straight = DmaBuf::allocate(self.format.size as usize)?;
        let size = (self.format.width, self.format.height);
        let mut picture = vec![0; self.format.size as usize];
        // SAFETY: the processors are finished with one, and nobody else knows the other.
        unsafe {
            lens.straighten(size, self.format.stride as usize, &made.picture.map()?, &mut picture)?;
            straight.write(&picture)?;
        }
        Ok(Made { picture: straight, ..made })
    }

    fn develop(&self, frames: &[(&DmaBuf, IspSettings)], plan: &Plan) -> Result<Made> {
        let raws = frames.iter().map(|(buffer, s)| Raw {
            buffer,
            shot: raw_shot(&self.tree, s),
            exposure_ns: s.exposure_ns,
            gain: s.gain,
            black: s.black_level[1],
            shading: s.shading_gains,
        });
        let mut raws: Vec<_> = raws.collect();
        let (base, last) = (plan.base(raws.len()), raws.len().saturating_sub(1));
        if base > 0 {
            raws.swap(base, last);
            raws.reverse();
        }
        let first = *raws.first().ok_or_else(|| Error::Unsupported("a photo without a frame".into()))?;
        let single = || Ok(Made { picture: self.single(&first)?, kind: Kind::Single, frames: 1 });
        let merged = |raws: &[Raw]| match self.merged {
            Some(_) => Ok(Made { picture: self.merge(raws)?, kind: Kind::Merged, frames: raws.len() }),
            None => self.average(raws),
        };
        let photo = || match plan.kind {
            Kind::Single => single(),
            Kind::Merged => merged(&raws),
            Kind::Hdr | Kind::LowLightHdr if self.merged.is_none() => self.widened(&raws),
            Kind::Hdr | Kind::LowLightHdr => self.hdr(&raws, plan),
            Kind::Night if self.merged.is_none() => Ok(Made { kind: Kind::Night, ..self.average(&raws)? }),
            Kind::Night => fallback(self.night(&raws), |e| {
                eprintln!("a merged photo instead of a night photo: {e}");
                merged(&raws[..raws.len().min(5)])
            }),
        };
        // The driver restarts the processors after a failure, which ends the jobs of everybody.
        let again = fallback(photo(), |e| {
            eprintln!("a photo needs another try: {e}");
            photo()
        });
        let own = again.or_else(|e| {
            eprintln!("a photo without the manufacturer's programs: {e}");
            self.average(&raws)
        });
        own.or_else(|e| {
            eprintln!("a photo of one frame instead of {}: {e}", raws.len());
            single()
        })
    }

    fn single(&self, raw: &Raw) -> Result<DmaBuf> {
        let (developer, finisher, developed, picture, format) = processors(self.raw, self.scale)?;
        let developed = allocate(&developed)?;
        let photo = allocate(&[format.size])?;
        let settings = raw.shaded(bps(&self.tree, &raw.shot)?);
        Step::new(developer, DEVELOPER)?.run(&settings, &[self.whole(raw.buffer)], &parts(&developed))?;
        let controls = still(&self.tree, &raw.shot, picture)?;
        Step::new(finisher, FINISHER)?.run(&controls, &parts(&developed)[..picture.passes], &parts(&photo))?;
        only(photo)
    }

    /// Merge the frames with about the light of the first one into one raw frame, and develop that.
    fn average(&self, raws: &[Raw]) -> Result<Made> {
        let (merged, _, count, used) = self.averaged(raws)?;
        Ok(Made { picture: self.develop_own(&raws[0], &merged, used)?, kind: Kind::Merged, frames: count })
    }

    /// The same, with the light of the next frame, which is darker, where the others are white.
    fn widened(&self, raws: &[Raw]) -> Result<Made> {
        let (mut merged, layout, count, used) = self.averaged(raws)?;
        let Some(dark) = raws.last().filter(|dark| dark.light() * SIMILAR < raws[0].light()) else {
            return Err(Error::Unsupported("no darker frame".into()));
        };
        let darker = Frame {
            // SAFETY: the caller has finished frames.
            raw: &unsafe { dark.buffer.map()? },
            times: (raws[0].light() / dark.light()) as f32,
            noise: self.raw_noise(dark.gain)?,
        };
        widen(&mut merged, &darker, &layout, threads());
        Ok(Made { picture: self.develop_own(&raws[0], &merged, used)?, kind: Kind::Hdr, frames: count + 1 })
    }

    /// A merged raw frame, which has so much less noise as with a lower gain.
    fn develop_own(&self, first: &Raw, merged: &[u8], used: f32) -> Result<DmaBuf> {
        let buffer = DmaBuf::allocate(merged.len())?;
        // SAFETY: nobody else knows the new memory.
        unsafe { buffer.write(merged)? };
        let shot = Shot { gain: (first.shot.gain / f64::from(used)).max(1.0), ..first.shot };
        self.single(&Raw { buffer: &buffer, shot, ..*first })
    }

    /// For `Layout`.
    fn raw_noise(&self, gain: f32) -> Result<(f32, f32)> {
        let unknown = || Error::Unsupported("frames do not merge: the noise is unknown".into());
        let Processor { read, shot, .. } = self.noise.ok_or_else(unknown)?;
        let gain = f64::from(gain);
        // Whole codes add a twelfth.
        Ok((((read[0] + read[1] * gain).powi(2) + 1.0 / 12.0) as f32, (shot * gain) as f32))
    }

    /// The merged raw frame, how many frames there were and how many went into a pixel on average.
    fn averaged(&self, raws: &[Raw]) -> Result<(Vec<u8>, Layout, usize, f32)> {
        let unfit = |why: &str| Error::Unsupported(format!("frames do not merge: {why}"));
        let first = &raws[0];
        let times = |raw: &Raw| first.light() / raw.light();
        let count = raws.iter().take_while(|raw| (1.0 / SIMILAR..=SIMILAR).contains(&times(raw))).count();
        if count < 2 {
            return Err(unfit("only one has about this light"));
        }
        if self.raw.width % 4 != 0 || BayerOrder::ALL.iter().all(|order| order.packed() != self.raw.fourcc) {
            return Err(unfit("their format"));
        }
        if available() < OWN_MEMORY {
            return Err(unfit("too little free memory"));
        }
        let layout = Layout {
            width: self.raw.width as usize,
            height: self.raw.height as usize,
            stride: self.raw.stride as usize,
            black: first.black * WHITE,
            noise: self.raw_noise(first.gain)?,
        };
        let mut merged = vec![0; layout.stride * layout.height];
        // SAFETY: the caller has finished frames.
        let used = unsafe {
            let frames = raws[..count].iter().map(|raw| Ok(raw.buffer.map()?)).collect::<Result<Vec<_>>>()?;
            let frames = frames.iter().zip(raws).map(|(frame, raw)| {
                Ok(Frame { raw: frame, times: times(raw) as f32, noise: self.raw_noise(raw.gain)? })
            });
            let frames = frames.collect::<Result<Vec<_>>>()?;
            merge(&frames, &layout, threads(), &mut merged)
        };
        Ok((merged, layout, count, used))
    }

    fn tuning(&self) -> Result<&Tree> {
        self.merged.as_ref().ok_or_else(|| Error::Unsupported("no tuning for merged photos".into()))
    }

    fn light(&self, raw: &Raw) -> Result<Light> {
        let helper = self.tuning()?.get("helper")?;
        Ok(Light {
            camera: helper.get("camera")?.number()? as u32,
            seconds: (raw.exposure_ns / 1e9) as f32,
            iso: raw.gain * helper.get("iso")?.number()? as f32,
            white_balance: [0, 2].map(|i| (raw.shot.white_balance[i] / raw.shot.white_balance[1]) as f32),
            lux: raw.shot.lux as u32,
        })
    }

    fn night(&self, raws: &[Raw]) -> Result<Made> {
        let light = self.light(&raws[0])?;
        let room = available().saturating_sub(NIGHT_MEMORY.0) / NIGHT_MEMORY.1;
        let count = raws.len().min(room as usize).min(*NIGHT_FRAMES.end());
        if count < *NIGHT_FRAMES.start() {
            return Err(Error::Unsupported(format!("{} frames, and memory for {room}", raws.len())));
        }
        if count < raws.len() {
            eprintln!("a night photo of {count} frames instead of {}", raws.len());
        }
        let raw = PixelFormat { size: self.raw.stride * self.raw.height, ..self.raw };
        let merged = DmaBuf::allocate(raw.size as usize)?;
        let buffers: Vec<_> = raws[..count].iter().map(|raw| raw.buffer).collect();
        Helper::connect()?.night(&light, raw, &buffers, &merged)?;
        let picture = self.single(&Raw { buffer: &merged, ..raws[0] })?;
        Ok(Made { picture, kind: Kind::Night, frames: count })
    }

    fn hdr(&self, raws: &[Raw], plan: &Plan) -> Result<Made> {
        let mut groups = vec![&raws[..0]; plan.pictures.len()];
        let mut rest = raws;
        for i in plan.order() {
            let missing = || Error::Unsupported("there are too few frames".into());
            (groups[i], rest) = rest.split_at_checked(plan.pictures[i].1).ok_or_else(missing)?;
        }
        let main = groups.iter().position(|group| group.len() > 1);
        let main = main.ok_or_else(|| Error::Unsupported("a plan without equal frames".into()))?;
        let merged = self.merge(groups[main])?;
        match self.combine(&groups, (main, &merged), plan) {
            Ok(picture) => Ok(Made { picture, kind: plan.kind, frames: raws.len() }),
            Err(e @ Error::HelperTimeout(_)) => Err(e),
            Err(e) => {
                eprintln!("a photo without high dynamic range: {e}");
                Ok(Made { picture: merged, kind: Kind::Merged, frames: groups[main].len() })
            }
        }
    }

    fn combine(&self, groups: &[&[Raw]], (main, merged): (usize, &DmaBuf), plan: &Plan) -> Result<DmaBuf> {
        if self.scale > 1 {
            return Err(Error::Unsupported("the libraries do not take enlarged pictures".into()));
        }
        if available() < HDR_MEMORY {
            return Err(Error::Unsupported("too little free memory".into()));
        }
        let first = &groups[0][0];
        let mut pictures = vec![];
        for group in groups {
            let shot = Shot { lux: first.shot.lux, ..group[0].shot };
            pictures.push(if group.len() > 1 { None } else { Some(self.single(&Raw { shot, ..group[0] })?) });
        }
        debug_assert!(pictures[main].is_none());
        let stops = (0..groups.len()).map(|i| plan.stops(i).unwrap_or(0.0));
        let pictures: Vec<_> = pictures.iter().map(|p| p.as_ref().unwrap_or(merged)).zip(stops).collect();
        let photo = DmaBuf::allocate(self.format.size as usize)?;
        let mut helper = Helper::connect()?;
        let light = self.light(first)?;
        let (whole, missing) = (f64::from(self.raw.height), self.missing as f64);
        let share = 1.0 - 2.0 * missing / whole;
        let faces: Vec<_> =
            self.faces.iter().map(|[x, y, w, h]| [*x, y * share + missing / whole, *w, h * share]).collect();
        helper.faces(&light, self.format, &faces)?;
        helper.hdr(&light, plan.kind == Kind::LowLightHdr, self.format, &pictures, &photo)?;
        Ok(photo)
    }

    fn whole<'a>(&self, raw: &'a DmaBuf) -> (&'a DmaBuf, u32) {
        (raw, self.raw.stride * self.raw.height)
    }

    fn merge(&self, frames: &[Raw]) -> Result<DmaBuf> {
        let tree = self.tuning()?;
        if !(3..=5).contains(&frames.len()) {
            return Err(Error::Unsupported(format!("{} frames do not merge", frames.len())));
        }
        if available() < MEMORY {
            return Err(Error::Unsupported("too little free memory".into()));
        }
        let (count, picture) = (frames.len() as u32, self.picture);
        let mut helper = Helper::connect()?;
        let small = merged::registration(picture);
        let raws: Vec<_> = frames.iter().map(|raw| raw.buffer).collect();
        let (first, last) = (&frames[0].shot, &frames[frames.len() - 1].shot);
        let settings = |job: Job| {
            Ok(match job {
                Job::Develop(i) => frames[i].shaded(merged::raw(tree, &frames[i].shot, frames[i].shot.contrast)?),
                Job::Prefilter => merged::prefilter(tree, first, count, picture)?,
                Job::Mix(i, warp) => merged::merge(tree, &frames[i].shot, (i as u32, count), &warp, picture)?,
                Job::Clean => merged::clean(tree, last)?,
                Job::Finish => merged::finish(tree, last, picture)?,
            })
        };
        self.jobs(&raws, settings, |first, next| helper.align([first, next], small))
    }

    fn jobs(
        &self,
        raws: &[&DmaBuf],
        settings: impl Fn(Job) -> Result<Controls>,
        mut align: impl FnMut(&DmaBuf, &DmaBuf) -> Result<[f32; 9]>,
    ) -> Result<DmaBuf> {
        let size = (self.raw.width, self.raw.height);
        let large = (self.scale * size.0, self.scale * size.1);
        let step = |node, name, input, output| Step::open(node, name, (size, input), (size, output));
        let (mut prefilter, pyramid, average) = step(MERGER, "prefilter", PYRAMID, AVERAGE)?;
        let (mut shrink, quarter, smaller) = step(MERGER, "shrink", QUARTER, SMALLER)?;
        let (mut mix, pair, mixed) = step(MERGER, "mix", PAIR, AVERAGE)?;
        let (mut mix_last, last_pair, merged) = step(MERGER, "last mix", PAIR, MERGED)?;
        let (mut develop, raw, compared) = step(DEVELOPER, "develop", self.raw.fourcc, COMPARED)?;
        let (mut clean, to_clean, cleaned) = step(DEVELOPER, "clean", MERGED, PYRAMID)?;
        let (mut finish, to_finish, photo) = Step::open(FINISHER, "finish", (size, PYRAMID), (large, NV12))?;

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
        let small_copies = allocate(&[compared[4]; 2])?;
        let averages = [allocate(&average)?, allocate(&average)?];
        let (smaller, merged, photo) = (allocate(&smaller)?, allocate(&merged)?, allocate(&photo)?);
        let developed = |copy: usize| [parts(&pyramid), parts(&small_copies[copy..=copy])].concat();

        develop.run(&settings(Job::Develop(0))?, &[self.whole(raws[0])], &developed(0))?;
        prefilter.run(&settings(Job::Prefilter)?, &parts(&pyramid), &parts(&averages[0]))?;
        for (i, raw) in raws.iter().enumerate().skip(1) {
            let (old, new) = (&averages[(i - 1) % 2], &averages[i % 2]);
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

/// The numbers are those of the frames, and the matrix says where one shows a point of the first.
#[derive(Debug, Clone, Copy)]
enum Job {
    Develop(usize),
    Prefilter,
    Mix(usize, [f32; 9]),
    Clean,
    Finish,
}

fn threads() -> usize {
    thread::available_parallelism().map_or(1, usize::from)
}

fn change(from: &DmaBuf, work: impl FnOnce(&[u8]) -> Vec<u8>) -> Result<DmaBuf> {
    // SAFETY: the callers have finished frames, and nobody else knows the new memory.
    unsafe {
        let data = work(&from.map()?);
        let to = DmaBuf::allocate(data.len())?;
        to.write(&data)?;
        Ok(to)
    }
}

/// Repeat the first and the last two lines, which have all colours of a raw frame.
fn pad(raw: &[u8], stride: usize, missing: usize) -> Vec<u8> {
    [raw[..2 * stride].repeat(missing / 2), raw.to_vec(), raw[raw.len() - 2 * stride..].repeat(missing / 2)].concat()
}

fn cut(picture: &[u8], stride: usize, height: usize, missing: usize) -> Vec<u8> {
    let (luma, chroma) = picture.split_at(stride * height);
    let part = |plane: &[u8], height, missing| plane[stride * missing..stride * (height - missing)].to_vec();
    [part(luma, height, missing), part(chroma, height / 2, missing / 2)].concat()
}

fn available() -> u64 {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let line = info.lines().find_map(|line| line.strip_prefix("MemAvailable:"));
    line.and_then(|v| v.trim().trim_end_matches(" kB").parse().ok()).unwrap_or(0)
}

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

struct Step {
    converter: Converter,
    name: &'static str,
}

impl Step {
    fn new(mut converter: Converter, name: &'static str) -> Result<Self> {
        converter.start(1, 1)?;
        Ok(Self { converter, name })
    }

    fn open(
        node: &str,
        name: &'static str,
        input: ((u32, u32), FourCc),
        output: ((u32, u32), FourCc),
    ) -> Result<(Self, Vec<u32>, Vec<u32>)> {
        let wanted = [input, output];
        let [from, to] = wanted.map(|(size, fourcc)| Some(unpadded(size, fourcc)));
        let (converter, formats) = Converter::open(&existing(node)?, from, to)?;
        if formats.iter().zip(wanted).any(|(f, wanted)| ((f.width, f.height), f.fourcc) != wanted) {
            return Err(Error::Unsupported(format!("{node} does not {name}: {formats:?}")));
        }
        let [input, output] = formats.map(|f| f.sizes);
        Ok((Self::new(converter, name)?, input, output))
    }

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

    #[test]
    fn a_timed_out_merge_is_not_sent_again() {
        let timeout = Err(Error::HelperTimeout("request R".into()));
        let result = fallback(timeout, |_| Ok(()));
        assert!(matches!(result, Err(Error::HelperTimeout(_))));
    }

    #[test]
    fn missing_lines_come_and_go() {
        assert_eq!(pad(&[1, 2, 3, 4], 1, 4), [1, 2, 1, 2, 1, 2, 3, 4, 3, 4, 3, 4]);
        let picture: Vec<u8> = (0..24).collect();
        assert_eq!(cut(&picture, 2, 8, 2), [4, 5, 6, 7, 8, 9, 10, 11, 18, 19, 20, 21]);
    }

    /// The original's raw frames through our settings, for `replay.sh`, which is not published.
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
                (
                    Shot {
                        gain,
                        lux,
                        temperature_k,
                        contrast,
                        digital_gain,
                        white_balance: [r, g, b],
                        matrix: None,
                        tones: None,
                        led: 0.0,
                    },
                    exposures,
                )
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
