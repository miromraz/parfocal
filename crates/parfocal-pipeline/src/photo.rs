//! Photos on Titan 170: one processor (BPS) develops a raw frame, and the one for noise and
//! sharpness (IPE) finishes it. Both are converters from memory to memory. The driver is not
//! in mainline yet.

use crate::{
    ipe::converter,
    stock::{bps::bps, still::still, Picture, Shot, Tree},
    titan170::shot,
    Error, IspSettings, Result,
};
use parfocal_3a::FrameStats;
use parfocal_v4l2::{BayerOrder, Converter, DmaBuf, FourCc, Frame, PixelFormat, Planes, Rect};
use std::{
    collections::VecDeque,
    os::fd::{AsFd, BorrowedFd},
    sync::Arc,
    thread::sleep,
    time::{Duration, Instant},
};

/// Names of the video nodes.
const DEVELOPER: &str = "qcom-icp-bps";
const FINISHER: &str = "qcom-icp-ipe-still";
/// Both processors together need a tenth of this for a photo.
const STUCK: Duration = Duration::from_secs(2);
/// The picture with a quarter, a sixteenth and a 64th of the width as well, in formats that
/// only the two processors know.
const PYRAMID: FourCc = FourCc(u32::from_le_bytes(*b"QBPY"));
const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));

pub(crate) struct Photo {
    developer: Converter,
    finisher: Converter,
    tree: Arc<Tree>,
    picture: Picture,
    /// The raw frames.
    raw: PixelFormat,
    order: BayerOrder,
    inputs: Vec<DmaBuf>,
    /// The developed picture and its small copies, with the length of each.
    developed: Vec<(DmaBuf, u32)>,
    outputs: Vec<DmaBuf>,
    /// Bytes of an output buffer.
    size: u32,
    /// Outputs that nobody uses.
    free: VecDeque<u32>,
    /// The newest frame, until `apply`.
    fresh: Option<Frame>,
    /// The next one to work on. Photos take longer than frames, so others are left out.
    waiting: Option<(Frame, Shot)>,
    running: Option<(Frame, Shot)>,
    /// The light and what to measure, with the first frame that they are for. Oldest first.
    settings: VecDeque<(u32, (Shot, Meter))>,
    newest: Option<u32>,
    statistics: VecDeque<FrameStats>,
}

impl Photo {
    /// `raw` and `order` describe the frames. Returns the format of the photos, too.
    pub fn open(tree: Arc<Tree>, raw: PixelFormat, order: BayerOrder) -> Result<(Self, PixelFormat)> {
        let size = (raw.width, raw.height);
        let (developer, [input, developed]) = converter(DEVELOPER, size, raw.fourcc)?;
        let (finisher, [pyramid, output]) = converter(FINISHER, size, PYRAMID)?;
        let same = |planes: &Planes, fourcc| (planes.width, planes.height, planes.fourcc) == (size.0, size.1, fourcc);
        let fits = same(&input, raw.fourcc)
            && input.stride == raw.stride
            && input.sizes == [raw.stride * raw.height]
            && same(&developed, PYRAMID)
            && developed == pyramid
            && same(&output, NV12)
            && output.sizes == [output.stride * output.height * 3 / 2];
        if !fits {
            return Err(Error::Unsupported(format!("no photos of {raw:?}: {input:?} {developed:?} {output:?}")));
        }
        let format =
            PixelFormat { width: size.0, height: size.1, fourcc: NV12, stride: output.stride, size: output.sizes[0] };
        let memory = |bytes: u32| Ok((DmaBuf::allocate(bytes as usize)?, bytes));
        let photo = Self {
            developer,
            finisher,
            tree,
            picture: Picture { width: size.0, height: size.1, passes: developed.sizes.len() },
            raw: PixelFormat { size: input.sizes[0], ..raw },
            order,
            inputs: vec![],
            developed: developed.sizes.into_iter().map(memory).collect::<Result<_>>()?,
            outputs: vec![],
            size: format.size,
            free: VecDeque::new(),
            fresh: None,
            waiting: None,
            running: None,
            settings: VecDeque::new(),
            newest: None,
            statistics: VecDeque::new(),
        };
        // Better now than at the first frame, because the caller still has another way.
        let white_balance = [2.0, 1.0, 2.0];
        let shot =
            Shot { gain: 1.0, lux: 200.0, temperature_k: 5000.0, contrast: 1.0, digital_gain: 1.0, white_balance };
        bps(&photo.tree, &shot)?;
        still(&photo.tree, &shot, photo.picture)?;
        Ok((photo, format))
    }

    /// Get ready for raw frames in `inputs`.
    pub fn allocate(&mut self, inputs: &[DmaBuf], outputs: u32) -> Result<()> {
        self.inputs = inputs.iter().map(DmaBuf::try_clone).collect::<parfocal_v4l2::Result<_>>()?;
        for _ in 0..outputs {
            self.outputs.push(DmaBuf::allocate(self.size as usize)?);
        }
        self.developer.start(inputs.len() as u32, 1)?;
        Ok(self.finisher.start(1, outputs)?)
    }

    pub fn outputs(&self) -> &[DmaBuf] {
        &self.outputs
    }

    /// Nobody uses this output any more.
    pub fn give(&mut self, output: u32) -> Result<()> {
        self.free.push_back(output);
        // A frame may have waited for it.
        self.develop()
    }

    /// Take a raw frame. Returns the one before if nothing was done with it.
    pub fn take(&mut self, frame: Frame) -> Option<Frame> {
        self.newest = Some(frame.sequence);
        self.fresh.replace(frame)
    }

    /// Call it for each frame, once the sensor has its new settings. They are urgent, and
    /// this measures the frame and starts to make a photo of it, which takes a while.
    /// `settings` are for the second frame from now, like those of the image processor.
    /// Returns a frame that is left out.
    pub fn apply(&mut self, settings: &IspSettings) -> Result<Option<Frame>> {
        let meter = Meter {
            black_level: settings.black_level,
            window: settings.meter.unwrap_or(settings.crop),
            chosen: settings.meter.is_some(),
        };
        let first = self.newest.map_or(0, |n| n.wrapping_add(2));
        self.settings.push_back((first, (shot(settings), meter)));
        if self.settings.len() > 8 {
            self.settings.pop_front();
        }

        let Some(frame) = self.fresh.take() else { return Ok(None) };
        let known = self.settings.iter().rev().find(|(first, _)| *first <= frame.sequence);
        let Some((_, (shot, meter))) = known.or(self.settings.front()).copied().filter(|_| !frame.corrupt) else {
            return Ok(Some(frame));
        };
        let unused = self.waiting.replace((frame, shot)).map(|(frame, _)| frame);
        self.develop()?;
        // SAFETY: the driver gets the buffer back only after this, and the processor reads it.
        let raw = unsafe { self.inputs[frame.index as usize].map()? };
        self.statistics.extend(measure(&raw, self.raw.stride as usize, self.order, &meter, frame.sequence));
        Ok(unused)
    }

    pub fn take_statistics(&mut self) -> Option<FrameStats> {
        self.statistics.pop_front()
    }

    /// Readable when `advance` has something to do.
    pub fn poll_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        [&self.developer, &self.finisher].into_iter().filter(|c| c.busy()).map(|c| c.as_fd())
    }

    /// Move along. Returns the raw frame that is not needed any more, and a photo, whose
    /// `index` names an output.
    pub fn advance(&mut self) -> Result<(Option<Frame>, Option<Frame>)> {
        let (mut raw, mut photo) = (None, None);
        if let Some(good) = self.finisher.finish()? {
            check(good, FINISHER)?;
            if let (Some((frame, _)), Some(output)) = (self.running.take(), self.free.pop_front()) {
                photo = Some(Frame { index: output, bytes_used: self.size, ..frame });
            }
        }
        if let (Some(good), Some((frame, shot))) = (self.developer.finish()?, self.running) {
            check(good, DEVELOPER)?;
            raw = Some(frame);
            self.finish(&frame, &shot)?;
        }
        self.develop()?;
        Ok((raw, photo))
    }

    /// Start with the frame that waits, when all is ready for it.
    fn develop(&mut self) -> Result<()> {
        if self.running.is_some() || self.free.is_empty() {
            return Ok(());
        }
        let Some((frame, shot)) = self.waiting.take() else { return Ok(()) };
        send(&self.developer, &bps(&self.tree, &shot)?)?;
        let input = [(&self.inputs[frame.index as usize], self.raw.size)];
        let output: Vec<_> = self.developed.iter().map(|(buffer, size)| (buffer, *size)).collect();
        self.developer.run((frame.index, &input), (0, &output), frame.timestamp_ns)?;
        self.running = Some((frame, shot));
        Ok(())
    }

    fn finish(&mut self, frame: &Frame, shot: &Shot) -> Result<()> {
        send(&self.finisher, &still(&self.tree, shot, self.picture)?)?;
        let input: Vec<_> = self.developed.iter().map(|(buffer, size)| (buffer, *size)).collect();
        // `develop` made sure that there is one.
        let output = self.free[0];
        let target = [(&self.outputs[output as usize], self.size)];
        Ok(self.finisher.run((0, &input), (output, &target), frame.timestamp_ns)?)
    }
}

/// Makes photos of raw frames that a stream kept, one after the other.
pub struct Developer {
    photo: Photo,
    format: PixelFormat,
}

impl Developer {
    /// `tuning` is the manufacturer's, as for the backend. `raw` and `order` describe the frames.
    pub fn open(tuning: &[u8], raw: PixelFormat, order: BayerOrder) -> Result<Self> {
        let (photo, format) = Photo::open(Arc::new(Tree::parse(tuning)?), raw, order)?;
        Ok(Self { photo, format })
    }

    /// Of the photos.
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// Waits until the photo is finished. After an error, open another developer.
    pub fn make(&mut self, frames: &[(&DmaBuf, IspSettings)]) -> Result<&DmaBuf> {
        let [(raw, settings)] = frames else {
            return Err(Error::Unsupported(format!("a photo of {} frames", frames.len())));
        };
        let photo = &mut self.photo;
        if photo.outputs.is_empty() {
            photo.allocate(&[raw.try_clone()?], 1)?;
        }
        photo.inputs = vec![raw.try_clone()?];
        let frame = Frame { index: 0, sequence: 0, timestamp_ns: 0, bytes_used: self.format.size, corrupt: false };
        photo.waiting = Some((frame, shot(settings)));
        photo.give(0)?;
        let begin = Instant::now();
        while photo.advance()?.1.is_none() {
            if begin.elapsed() > STUCK {
                return Err(Error::Unsupported("the processors do not finish".into()));
            }
            sleep(Duration::from_millis(1));
        }
        Ok(&photo.outputs[0])
    }
}

fn check(good: bool, name: &str) -> Result<()> {
    good.then_some(()).ok_or_else(|| Error::Unsupported(format!("{name} failed")))
}

fn send(to: &Converter, controls: &[(u32, Vec<u8>)]) -> Result<()> {
    let controls: Vec<_> = controls.iter().map(|(id, data)| (*id, &data[..])).collect();
    Ok(to.set_controls(&controls)?)
}

/// What to measure in a raw frame.
#[derive(Debug, Clone, Copy)]
struct Meter {
    /// R, Gr, Gb and B as fractions of full scale.
    black_level: [f32; 4],
    window: Rect,
    /// Someone chose this window. Otherwise its middle decides the focus.
    chosen: bool,
}

/// Measure a raw frame like the software ISP's shader `stats.comp`, on fewer pixels.
fn measure(raw: &[u8], stride: usize, order: BayerOrder, meter: &Meter, sequence: u32) -> Option<FrameStats> {
    // A table, because dividing for each pixel takes longer than all the rest.
    let brightness = meter.black_level.map(|b| {
        let black = (b * 1023.0).round() as u32;
        let span = 1023 - black.min(1022);
        std::array::from_fn::<_, 1024, _>(|v| ((v as u32).saturating_sub(black) * 1023 + span / 2) / span)
    });
    let order = match order {
        BayerOrder::RGGB => 0,
        BayerOrder::GRBG => 1,
        BayerOrder::GBRG => 2,
        BayerOrder::BGGR => 3,
    };
    let Rect { left, top, width, height } = meter.window;
    let (left, top, width, height) = (left as usize, top as usize, width as usize, height as usize);
    if (left + width).div_ceil(4) * 5 > stride || (top + height) * stride > raw.len() {
        return None;
    }
    // Four pixels in five bytes, the last one with the lowest bits of all.
    let linear = |x: usize, y: usize| {
        let group = &raw[y * stride + x / 4 * 5..][..5];
        let value = (u32::from(group[x % 4]) << 2) | ((u32::from(group[4]) >> (2 * (x % 4))) & 3);
        brightness[((x & 1) | ((y & 1) << 1)) ^ order][value as usize]
    };
    let step = match width * height {
        0..=0x1_0000 => 2,
        0x1_0001..=0x4_0000 => 4,
        0x4_0001..=0x10_0000 => 8,
        _ => 16,
    };
    let mut histogram = vec![0; 256];
    let (mut sums, mut valid, mut edges, mut level) = ([0; 3], 0, 0, 0);
    for v in (0..height.saturating_sub(1)).step_by(step) {
        for u in (0..width.saturating_sub(1)).step_by(step) {
            let (x, y) = (left + u, top + v);
            // Where red is in this square of 2x2 pixels.
            let red = ((x & 1) | ((y & 1) << 1)) ^ order;
            let at = |colour: usize| (x + ((red ^ colour) & 1), y + ((red ^ colour) >> 1));
            let of = |colour| linear(at(colour).0, at(colour).1);
            let (r, gr, gb, b) = (of(0), of(1), of(2), of(3));
            let g = (gr + gb).div_ceil(2);
            histogram[((54 * r + 183 * g + 19 * b) >> 10) as usize] += 1;
            if [r, gr, gb, b].iter().all(|c| (1..1023).contains(c)) {
                [r, g, b].iter().zip(&mut sums).for_each(|(value, sum)| *sum += value);
                valid += 1;
            }
            let middle = |at: usize, all: usize| (all..3 * all).contains(&(4 * at));
            let (gx, gy) = at(1);
            let inside = gx + 2 < left + width && gy + 2 < top + height;
            if inside && (meter.chosen || (middle(u, width) && middle(v, height))) {
                edges += (linear(gx + 2, gy).abs_diff(gr) + linear(gx, gy + 2).abs_diff(gr)) / 2;
                level += gr;
            }
        }
    }
    Some(FrameStats {
        sequence,
        luma_histogram: histogram,
        mean_rgb: sums.map(|sum| sum as f32 / (valid.max(1) as f32 * 1023.0)),
        sharpness: edges as f32 / level.max(1) as f32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raw_frame_is_measured_in_its_colours() {
        let (width, height, stride) = (64usize, 48usize, 80usize);
        // Per colour: red, green, green, blue. The black level is 64.
        let values = [164, 264, 264, 464];
        for order in BayerOrder::ALL {
            let parity = BayerOrder::ALL.iter().position(|o| *o == order).unwrap();
            let mut raw = vec![0u8; stride * height];
            for (x, y) in (0..height).flat_map(|y| (0..width).map(move |x| (x, y))) {
                let value: u32 = values[((x & 1) | ((y & 1) << 1)) ^ parity];
                let group = &mut raw[y * stride + x / 4 * 5..][..5];
                group[x % 4] = (value >> 2) as u8;
                group[4] |= ((value & 3) << (2 * (x % 4))) as u8;
            }
            for left in 0..2 {
                let window = Rect { left, top: 0, width: 62, height: 48 };
                let black_level = [64.0 / 1023.0; 4];
                let stats = measure(&raw, stride, order, &Meter { black_level, window, chosen: true }, 7).unwrap();
                let want = [100.0, 200.0, 400.0].map(|v: f32| (v * 1023.0 / 959.0).round() / 1023.0);
                assert_eq!((stats.sequence, stats.sharpness), (7, 0.0));
                assert!(stats.mean_rgb.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-5), "{order:?} {stats:?}");
                assert_eq!(stats.luma_histogram.iter().sum::<u32>(), 31 * 24);
            }
        }
        let outside = Rect { left: 0, top: 0, width: 64, height: 49 };
        let meter = Meter { black_level: [0.0; 4], window: outside, chosen: true };
        assert_eq!(measure(&vec![0; stride * height], stride, BayerOrder::RGGB, &meter, 0), None);
    }
}
