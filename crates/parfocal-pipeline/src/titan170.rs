//! The image processor (IFE) in Qualcomm's Titan 170 camera block, through the settings and
//! statistics nodes of an extended CAMSS driver, not in mainline yet.
//!
//! Both nodes carry the generic container of `linux/v4l2-isp.h`. The blocks and their units
//! are those of the driver's `qcom-camss-config.h`, version 1.

use crate::{
    stock::{
        block::{Block, Driver, Kind},
        ife::{change_shading, ife, shading_mesh},
        own::srgb,
        temperature, Shot, Tree,
    },
    Error, FocusWindows, IspSettings, RawStatistics, Result, ShadingMesh, FOCUS_BLOCK,
};
use parfocal_3a::{light_index, Cells, FrameStats, LensShading};
use parfocal_v4l2::{BayerOrder, FourCc, MbusFormat, MetaQueue, Rect};
use std::{collections::VecDeque, path::Path, sync::Arc};

const SETTINGS: FourCc = FourCc(u32::from_le_bytes(*b"QCIP"));
const STATISTICS: FourCc = FourCc(u32::from_le_bytes(*b"QCIS"));
const VERSION: u32 = 1;
/// The processor works with 14 bits, whatever the sensor sends.
const WHITE: f32 = 16383.0;
/// Pixels in a line that the scaler can send on.
const LONGEST_LINE: u32 = 4096;
const FOCUS_GRID: u32 = 5;
/// Pixels and lines at each edge that the SM7125 does not measure for the focus. Measured: a window there, or two that
/// overlap, stop the capture with a bus fault.
const FOCUS_MARGINS: (u32, u32) = (128, 32);
/// Readouts of the Galaxy A52 that are too fast for one half of the hardware, so each half gets a part.
const HALVED: [(u32, u32); 3] = [(3328, 1872), (2000, 1128), (3264, 1836)];
/// Nodes of the lens shading mesh.
const MESH: (u32, u32) = (17, 13);

/// The driver has settings for these readouts alone, and says so only when the stream starts.
pub(crate) fn accepts(readout: MbusFormat) -> bool {
    let sizes: &[(u32, u32)] = match BayerOrder::from_mbus(readout.code) {
        Some(BayerOrder::GRBG) => {
            &[(4624, 3468), (4624, 2604), (3328, 1872), (2000, 1128), (4000, 3000), (4000, 2256), (2576, 1932)]
        }
        Some(BayerOrder::RGGB) => {
            &[(3264, 2448), (3264, 1836), (2016, 1512), (2016, 1136), (4032, 3024), (4032, 2272), (1920, 1080)]
        }
        _ => &[],
    };
    sizes.contains(&(readout.width, readout.height))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Windows {
    crop: Rect,
    meter: Rect,
    focus: Rect,
}

pub(crate) struct Titan170 {
    settings: MetaQueue,
    statistics: MetaQueue,
    readout: (u32, u32),
    output: (u32, u32),
    picture: (u32, u32),
    /// The SM7150's driver: always the whole readout, one focus window, other numbers for some blocks.
    whole: bool,
    /// The part of the sensor's whole view that the readout shows: left, top, width, height.
    view: [f32; 4],
    sent: Vec<Vec<u8>>,
    pending: Option<(Windows, Shot)>,
    wanted: Option<Windows>,
    applied: VecDeque<(u32, (Windows, Shot))>,
    stock: Option<Stock>,
    raw: VecDeque<RawStatistics>,
}

pub(crate) struct Stock {
    pub tree: Arc<Tree>,
    pub alone: bool,
}

impl Titan170 {
    pub fn open(
        (settings, statistics): (&Path, &Path),
        readout: (u32, u32),
        output: (u32, u32),
        picture: (u32, u32),
        whole: bool,
        view: [f32; 4],
        stock: Option<Stock>,
    ) -> Result<Self> {
        Ok(Self {
            settings: MetaQueue::settings(settings, SETTINGS, 2)?,
            statistics: MetaQueue::statistics(statistics, STATISTICS, 4)?,
            readout,
            output,
            picture,
            whole,
            view,
            sent: vec![],
            pending: None,
            wanted: None,
            applied: VecDeque::new(),
            stock,
            raw: VecDeque::new(),
        })
    }

    /// Call it before the picture queue starts, and after the first `apply`.
    pub fn start(&mut self) -> Result<()> {
        self.settings.start()?;
        self.statistics.offer()?;
        Ok(self.statistics.start()?)
    }

    pub fn stop(&mut self) -> Result<()> {
        let stopped = self.statistics.stop();
        Ok(self.settings.stop().and(stopped)?)
    }

    /// Does nothing while the driver still works on an update, so call it for every frame.
    pub fn apply(&mut self, settings: &IspSettings) -> Result<()> {
        let mut windows = windows(settings, self.readout, self.output);
        if self.whole {
            windows.crop = Rect { left: 0, top: 0, width: self.readout.0, height: self.readout.1 };
        }
        self.wanted = Some(windows);
        self.reap()?;
        if self.pending.is_some() {
            return Ok(());
        }
        let shot = shot(settings);
        let driver = Driver::from_whole(self.whole);
        let mut blocks = if self.whole {
            let filters = self.stock.as_ref().and_then(|stock| stock.tree.member("ife")?.member("focus"));
            let own = filters.map(|filters| focus(filters, windows.focus, self.readout)).transpose()?;
            settings.focus.and_then(|focus| chosen(focus, self.readout)).or(own).into_iter().collect()
        } else {
            common(&windows, settings.focus, self.readout)
        };
        blocks.extend(match &self.stock {
            Some(stock) => ife(&stock.tree, &shot, stock.alone, self.readout, driver)?,
            None => encode(settings, driver),
        });
        // The manufacturer's tuning can have its own, which changes with the light.
        let shaded = blocks.iter_mut().find(|block| block.starts_with(&Kind::LensShading.number().to_le_bytes()));
        match (shaded, settings.shading_gains, settings.lens_shading) {
            (Some(block), Some(gains), _) => change_shading(block, gains),
            (None, _, Some(shading)) => blocks.push(mesh(shading, settings.daylight, self.readout, self.view)),
            (None, _, None) => blocks.extend(Block::disable(Kind::LensShading, &self.sent)),
            _ => {}
        }
        let changed: Vec<&Vec<u8>> = blocks.iter().filter(|b| !self.sent.contains(b)).collect();
        if !changed.is_empty() && self.settings.send(&container(&changed))? {
            self.pending = Some((windows, shot));
            self.sent = blocks;
        }
        Ok(())
    }

    pub fn shading_mesh(&self, lux: f32, temperature_k: f32) -> Option<ShadingMesh> {
        let tree = &self.stock.as_ref()?.tree;
        shading_mesh(tree, lux.into(), temperature_k.into(), self.readout).ok()?
    }

    fn reap(&mut self) -> Result<()> {
        while let Some(first) = self.settings.receive(|sequence, _| sequence)? {
            if let Some(update) = self.pending.take() {
                self.applied.push_back((first, update));
            }
            if self.applied.len() > 8 {
                self.applied.pop_front();
            }
        }
        Ok(())
    }

    pub fn update_of(&mut self, sequence: u32) -> Result<Option<(Windows, Shot)>> {
        self.reap()?;
        let known = self.applied.iter().rev().find(|(first, _)| *first <= sequence).or(self.applied.front());
        Ok(known.map(|(_, update)| *update))
    }

    pub fn locate(&mut self, sequence: u32, part: Rect) -> Result<Rect> {
        let whole = Rect { left: 0, top: 0, width: self.picture.0, height: self.picture.1 };
        Ok(self.update_of(sequence)?.map_or(whole, |(w, _)| {
            let crop = if self.picture.0 > self.output.0 { cut(w.crop, self.picture) } else { w.crop };
            project(part, crop, self.picture)
        }))
    }

    pub fn shown(&mut self, sequence: u32) -> Result<Rect> {
        let whole = Rect { left: 0, top: 0, width: self.readout.0, height: self.readout.1 };
        Ok(self.update_of(sequence)?.map_or(whole, |(w, _)| w.crop))
    }

    /// Leaves out frames that were measured in another place than the last settings ask for.
    pub fn take_statistics(&mut self) -> Result<Option<FrameStats>> {
        let read = |sequence, data: &[u8]| RawStatistics { sequence, data: data.to_vec() };
        while let Some(raw) = self.statistics.receive(read)? {
            let sequence = raw.sequence;
            self.statistics.offer()?;
            if raw.data.is_empty() {
                continue;
            }
            self.raw.truncate(1);
            self.raw.push_front(raw);
            let Some((windows, _)) = self.update_of(sequence)? else { continue };
            let current = self.wanted.is_some_and(|w| (w.meter, w.focus) == (windows.meter, windows.focus));
            let stats = decode(&self.raw[0].data, sequence, windows.meter, self.whole)
                .ok_or_else(|| Error::Unsupported("the driver sends unknown statistics".into()))?;
            if current {
                return Ok(Some(stats));
            }
        }
        Ok(None)
    }

    pub fn take_raw_statistics(&mut self) -> Option<RawStatistics> {
        self.raw.pop_back()
    }
}

/// The middle of `r` with the shape of a picture that is wider than `r`.
fn cut(r: Rect, picture: (u32, u32)) -> Rect {
    let height = r.width * picture.1 / picture.0;
    Rect { top: r.top + (r.height.saturating_sub(height) / 2) as i32, height, ..r }
}

/// If `part` does not fit there, its middle in the same shape.
fn project(part: Rect, crop: Rect, output: (u32, u32)) -> Rect {
    let room = |all: u32, own: u32| f64::from(all) / f64::from(own);
    let share = room(crop.width, part.width).min(room(crop.height, part.height));
    let part = if share < 1.0 {
        let less = |own: u32| (f64::from(own) * share).round() as u32;
        let (width, height) = (less(part.width), less(part.height));
        let left = part.left + (part.width - width) as i32 / 2;
        Rect { left, top: part.top + (part.height - height) as i32 / 2, width, height }
    } else {
        part
    };
    let side = |start: i32, length: u32, from: i32, all: u32, out: u32| {
        let scale = f64::from(out) / f64::from(all);
        let length = ((f64::from(length) * scale).round() as u32).clamp(2, out);
        let start = (f64::from(start - from) * scale).round().clamp(0.0, f64::from(out - length));
        (start as i32, length)
    };
    let (left, width) = side(part.left, part.width, crop.left, crop.width, output.0);
    let (top, height) = side(part.top, part.height, crop.top, crop.height, output.1);
    Rect { left, top, width, height }
}

fn windows(settings: &IspSettings, readout: (u32, u32), output: (u32, u32)) -> Windows {
    let shown = settings.crop;
    let crop = magnified(shaped(shown, readout, output), readout, output);
    let even = |v: u32| v & !1;
    // Without a request, the middle of the picture decides the focus.
    let middle = Rect {
        left: shown.left + (shown.width / 4) as i32,
        top: shown.top + (shown.height / 4) as i32,
        width: shown.width / 2,
        height: shown.height / 2,
    };
    let focus = settings.meter.unwrap_or(middle);
    // Cells of whole pixel pairs.
    let side = |at: i32, length: u32, all: u32, margin: u32| {
        let length = even(length.min(all - 2 * margin) / FOCUS_GRID).max(2) * FOCUS_GRID;
        (even((at.max(0) as u32).clamp(margin, all - margin - length)) as i32, length)
    };
    let (left, width) = side(focus.left, focus.width, readout.0, FOCUS_MARGINS.0);
    let (top, height) = side(focus.top, focus.height, readout.1, FOCUS_MARGINS.1);
    let focus = Rect { left, top, width, height };
    // As on Android, the light above and below a wide picture counts too.
    Windows { crop, meter: settings.meter.unwrap_or_else(|| shaped(shown, readout, readout)), focus }
}

fn shaped(shown: Rect, readout: (u32, u32), output: (u32, u32)) -> Rect {
    let side = |own: u32, other: u32, shape: (u32, u32), all: u32| own.max((other * shape.0 / shape.1) & !1).min(all);
    let mut width = side(shown.width, shown.height, output, readout.0);
    let mut height = side(shown.height, shown.width, (output.1, output.0), readout.1);
    // The readout may end before that. The driver wants the exact shape, so lose an edge.
    width = width.min((height * output.0).div_ceil(output.1).next_multiple_of(2));
    height = height.min((width * output.1).div_ceil(output.0).next_multiple_of(2));
    around(shown, (width, height), readout)
}

fn around(shown: Rect, (width, height): (u32, u32), readout: (u32, u32)) -> Rect {
    let start = |at: i32, length: u32, own: u32, all: u32| {
        (at + (length / 2) as i32 - (own / 2) as i32).clamp(0, all.saturating_sub(own) as i32) & !1
    };
    let (left, top) =
        (start(shown.left, shown.width, width, readout.0), start(shown.top, shown.height, height, readout.1));
    Rect { left, top, width, height }
}

/// The processor only makes pictures smaller, so a deep zoom gets more than was asked for.
fn magnified(shown: Rect, readout: (u32, u32), output: (u32, u32)) -> Rect {
    let least = output.0.max((readout.0 * output.0).div_ceil(LONGEST_LINE)).next_multiple_of(2);
    if shown.width >= least && shown.height >= output.1 {
        return shown;
    }
    let height = (least * output.1).div_ceil(output.0).next_multiple_of(2);
    around(shown, (least, height), readout)
}

fn container(blocks: &[&Vec<u8>]) -> Vec<u8> {
    let size = blocks.iter().map(|b| b.len() as u32).sum::<u32>();
    let mut data = [VERSION, size].map(u32::to_le_bytes).concat();
    blocks.iter().for_each(|b| data.extend_from_slice(b));
    data
}

pub(crate) fn shot(s: &IspSettings) -> Shot {
    let white_balance = s.white_balance.map(f64::from);
    if let Some(light) = s.light {
        return Shot {
            gain: light.gain.into(),
            lux: light.lux.into(),
            temperature_k: light.temperature_k.into(),
            contrast: light.contrast.into(),
            digital_gain: s.digital_gain.into(),
            white_balance,
            matrix: light.matrix,
            tones: light.tones,
            led: light.led.into(),
        };
    }
    // The noise and the light depend on both, and the manufacturer's control also counts both.
    let gain = f64::from(s.gain * s.digital_gain);
    Shot {
        gain: gain.max(1.0),
        lux: light_index(s.exposure_ns, gain),
        temperature_k: temperature(white_balance),
        contrast: 1.0,
        // Together with the white balance, because the statistics are taken before that.
        digital_gain: 1.0,
        white_balance: white_balance.map(|g| g * f64::from(s.digital_gain)),
        matrix: None,
        tones: None,
        led: 0.0,
    }
}

fn common(windows: &Windows, focus: Option<&FocusWindows>, readout: (u32, u32)) -> Vec<Vec<u8>> {
    let rect = |r: Rect| [r.left as u16, r.top as u16, r.width as u16, r.height as u16];
    let cell = (windows.focus.width / FOCUS_GRID, windows.focus.height / FOCUS_GRID);
    let own = || {
        let cells = std::array::from_fn(|i| {
            let (column, row) = (i as i32 % FOCUS_GRID as i32, i as i32 / FOCUS_GRID as i32);
            let (left, top) = (windows.focus.left + column * cell.0 as i32, windows.focus.top + row * cell.1 as i32);
            rect(Rect { left, top, width: cell.0, height: cell.1 })
        });
        (cells, focus_filter())
    };
    let (mut cells, filter) = match focus {
        Some(FocusWindows::Cells { cells, filter }) => {
            placed(cells, readout).map_or_else(own, |cells| (cells, *filter))
        }
        _ => own(),
    };
    if HALVED.contains(&readout) {
        in_both_halves(&mut cells, readout.0 as u16 / 2);
    }
    vec![
        Block::new(Kind::Crop).words(rect(windows.crop)).finish(16),
        Block::new(Kind::FocusCells).words(cells.into_iter().flatten()).longs(filter).finish(256),
    ]
}

/// A half without a window never finishes its frame, and the capture stops with a bus fault.
/// ponytail: the one that moves there counts 4 % for the focus. Goes when the driver does this itself.
fn in_both_halves(cells: &mut [[u16; 4]; 25], middle: u16) {
    const SIDE: u16 = 64;
    const AWAY: u16 = 256;
    let all = || (0..cells.len()).zip(cells.iter());
    let (far, left) = match all().filter(|(_, c)| c[0] + c[2] / 2 > middle).count() {
        0 => (all().min_by_key(|(_, c)| c[0]), middle + AWAY),
        25 => (all().max_by_key(|(_, c)| c[0]), middle - AWAY - SIDE),
        _ => return,
    };
    if let Some((i, &[_, top, _, height])) = far {
        cells[i] = [left, top, SIDE, height.min(SIDE)];
    }
}

/// Moves all windows of a service together into the part that the SM7125 measures. `None` if they do not fit or overlap.
fn placed(cells: &[[u16; 4]; 25], readout: (u32, u32)) -> Option<[[u16; 4]; 25]> {
    let mut out = cells.map(|c| c.map(i32::from));
    for (axis, all, margin) in
        [(0, readout.0 as i32, FOCUS_MARGINS.0 as i32), (1, readout.1 as i32, FOCUS_MARGINS.1 as i32)]
    {
        let first = out.iter().map(|c| c[axis]).min()?;
        let last = out.iter().map(|c| c[axis] + c[axis + 2]).max()?;
        if last - first > all - 2 * margin {
            return None;
        }
        let by = (margin - first).max(0) + (all - margin - last).min(0);
        out.iter_mut().for_each(|c| c[axis] += by);
    }
    let apart = |a: &[i32; 4], b: &[i32; 4]| (0..2).any(|i| a[i] + a[i + 2] <= b[i] || b[i] + b[i + 2] <= a[i]);
    let good = out.iter().enumerate().all(|(i, a)| out[..i].iter().all(|b| apart(a, b)));
    good.then(|| out.map(|c| c.map(|v| v as u16)))
}

impl Driver {
    fn from_whole(whole: bool) -> Self {
        if whole {
            Self::Sm7150
        } else {
            Self::Sm7125
        }
    }
}

/// The driver refuses a window outside of this part of the readout, and all other settings with it.
fn chosen(focus: &FocusWindows, readout: (u32, u32)) -> Option<Vec<u8>> {
    let FocusWindows::Block(block) = focus else { return None };
    let word = |at: usize| u32::from(u16::from_le_bytes([block[at], block[at + 1]]));
    let header = block[..8] == Block::new(Kind::FocusWindow).finish(FOCUS_BLOCK)[..8];
    let [left, top, width, height] = [16, 18, 20, 22].map(word);
    let inside = left >= 152 && top >= 36 && left + width <= readout.0 - 24 && top + height <= readout.1 - 4;
    let small = (11..readout.0 / 2).contains(&width) && (7..readout.1 / 2).contains(&height);
    (header && inside && small).then(|| block.to_vec())
}

/// One window with a filter for each direction, as the SM7150's driver takes it.
fn focus(filters: &Tree, window: Rect, readout: (u32, u32)) -> Result<Vec<u8>> {
    let side = |start: i32, length: u32, least: u32, all: u32, end: u32| {
        let length = length.clamp(16, all / 2) & !1;
        let start = (start.max(0) as u32).clamp(least, all - end - length);
        [(start & !1) as u16, (length - 1) as u16]
    };
    let [left, width] = side(window.left, window.width, 152, readout.0, 24);
    let [top, height] = side(window.top, window.height, 36, readout.1, 4);
    let numbers = |name: &str| -> Result<Vec<f64>> { Ok(filters.get(name)?.numbers()?) };
    let input = numbers("input")?;
    let mut block = Block::new(Kind::FocusWindow).longs([1, 0]).words([left, top, width, height]);
    // Which green, or the brightness of all colours. No tone curve.
    block = block.bytes([input.first() != Some(&1.0), false, false].map(u8::from)).bytes([0; 3]).words([0; 5]);
    let mut limits = vec![];
    for name in ["horizontal", "vertical"] {
        let all = numbers(name)?;
        let known = all.split_first_chunk::<10>().filter(|(_, rest)| rest.len() == 20);
        let Some((coefficients, [shift, rest @ ..])) = known else {
            return Err(Error::Unsupported("the tuning has unknown focus filters".into()));
        };
        block = block.words(coefficients.map(|c| c as i16 as u16)).bytes([*shift as u8, 0, 0, 0]);
        limits.push(rest.to_vec());
    }
    for limits in limits {
        block = block.longs([limits[0] as u32]).bytes(limits[2..].iter().map(|v| *v as u8));
        block = block.bytes([0]).words([limits[1] as u16]).bytes([0; 8]);
    }
    Ok(block.finish(FOCUS_BLOCK))
}

/// Without the manufacturer's tuning. The hardware counts green, blue, red.
fn encode(s: &IspSettings, driver: Driver) -> Vec<Vec<u8>> {
    const GBR: [usize; 3] = [1, 2, 0];
    let black = (s.black_level.iter().sum::<f32>() / 4.0).clamp(0.0, 0.5);
    let scale = (2048.0 / (1.0 - black)).round() as u32;
    let mut blocks =
        vec![Block::new(Kind::BlackLevel).words([(black * WHITE).round() as u16, 0]).longs([scale]).finish(32)];

    // A gain below 1 would turn clipped highlights pink.
    let least = s.white_balance.into_iter().fold(1.0, f32::min).max(0.01);
    let gain = |c: usize| (s.white_balance[c] / least * s.digital_gain * 1024.0).round().clamp(0.0, 32763.0);
    blocks.push(Block::new(Kind::Wb(driver)).words(GBR.map(|c| gain(c) as u16)).finish(32));

    let coefficients = GBR.into_iter().flat_map(|column| {
        GBR.map(|row| (s.colour_matrix[row][column] * 128.0).round().clamp(-2048.0, 2047.0) as i16 as u16 & 0xfff)
    });
    blocks.push(Block::new(Kind::Ccm(driver)).words(coefficients).finish(40));

    let toned = |light: f64| s.tones.map_or(light, |tones| tones.apply(light));
    let knot = |i: u32| (srgb(toned(f64::from(i) / 64.0)) * 1023.0).round() as u32;
    let curve = (0..64).map(|i| knot(i) | ((knot(i + 1) - knot(i)) << 10));
    blocks.push(Block::new(Kind::Gamma(driver)).longs(curve.clone().chain(curve.clone()).chain(curve)).finish(776));
    blocks
}

/// The middle of the band for the focus, in cycles for each pixel, and its quality.
const FOCUS_BAND: (f32, f32) = (1.0 / 12.0, 1.5);
/// Edges below a 16th of it are not counted, see docs/titan170-tables.md.
const FOCUS_NOISE: u32 = 800;

/// Two equal band filters. Each is the same band-pass twice (Bristow-Johnson, "Cookbook formulae for audio EQ biquad
/// filter coefficients") in signed Q14. The hardware adds the feedback.
fn focus_filter() -> [u32; 12] {
    let (sin, cos) = (std::f32::consts::TAU * FOCUS_BAND.0).sin_cos();
    let alpha = sin / (2.0 * FOCUS_BAND.1);
    let fixed = |v: f32| u32::from((v / (1.0 + alpha) * 16384.0).round() as i16 as u16);
    let [first, last, before, earlier] = [alpha, -alpha, 2.0 * cos, alpha - 1.0].map(fixed);
    let back = before | (earlier << 16);
    let filter = [first, last | (last << 16), back, first, back];
    let mut words = [FOCUS_NOISE; 12];
    words[..5].copy_from_slice(&filter);
    words[5..10].copy_from_slice(&filter);
    words
}

fn mesh(shading: &LensShading, daylight: Option<(&LensShading, f32)>, readout: (u32, u32), view: [f32; 4]) -> Vec<u8> {
    // Each cell has 8x8 parts, and all of this counts in 2x2 pixels.
    const FACTOR: u32 = 3;
    let side = |length: u32, nodes: u32| {
        let part = (length / 2).div_ceil((nodes - 1) << FACTOR).max(9);
        let cell = part << FACTOR;
        // The mesh is larger than the picture. This puts it in the middle.
        (part, cell, ((cell * (nodes - 1) - length / 2) / 2).min(cell - 1))
    };
    let (part_x, cell_x, offset_x) = side(readout.0, MESH.0);
    let (part_y, cell_y, offset_y) = side(readout.1, MESH.1);
    let node = |i: u32, cell: u32, offset: u32, length: u32, start: f32, share: f32| {
        let at = (i * cell) as f32 - offset as f32;
        start + (2.0 * at / length as f32).clamp(0.0, 1.0) * share
    };
    let (other, t) = daylight.unwrap_or((shading, 0.));
    let gains = (0..4).flat_map(|c| {
        (0..MESH.0 * MESH.1).map(move |i| {
            let x = node(i % MESH.0, cell_x, offset_x, readout.0, view[0], view[2]);
            let y = node(i / MESH.0, cell_y, offset_y, readout.1, view[1], view[3]);
            let a = shading.at(c, x, y);
            let b = other.at(c, x, y);
            ((a + t * (b - a)) * 1024.0).round().clamp(1024.0, 8191.0) as u16
        })
    });
    let geometry = [part_x, part_y, offset_x, offset_y].map(|v| v as u16);
    Block::new(Kind::LensShading).words(geometry).words([FACTOR as u16, 0, 0, 0]).words(gains).finish(1792)
}

/// What our own control gets from the driver's statistics of the whole readout, for replays.
pub fn light_statistics(data: &[u8], sequence: u32, readout: (u32, u32)) -> Option<FrameStats> {
    decode(data, sequence, Rect { left: 0, top: 0, width: readout.0, height: readout.1 }, false)
}

/// `None` when the data is not what the driver's header describes.
fn decode(data: &[u8], sequence: u32, area: Rect, whole: bool) -> Option<FrameStats> {
    let (header, data) = data.split_at_checked(8)?;
    if long(header, 0)? != VERSION {
        return None;
    }
    let mut rest = data.get(..long(header, 4)? as usize)?;
    let (mut light, mut sharpness) = (None, 0.0);
    while !rest.is_empty() {
        let size = long(rest, 4)? as usize;
        if size < 8 {
            return None;
        }
        let (block, after) = rest.split_at_checked(size)?;
        let kind = word(block, 0)?;
        if kind == Kind::LightStats(Driver::from_whole(whole)).number() {
            light = Some(grid(block, area)?);
        } else if kind == Kind::FocusStats.number() {
            sharpness = if whole { window_contrast(block)? } else { contrast(block)? };
        }
        rest = after;
    }
    let (luma_histogram, mean_rgb, cells) = light?;
    Some(FrameStats { sequence, luma_histogram, mean_rgb, sharpness, cells })
}

fn word(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn long(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Finer than for single pixels, because the mean of a dark cell is not rounded.
const STEPS: usize = 1024;

fn grid(block: &[u8], area: Rect) -> Option<(Vec<u32>, [f32; 3], Cells)> {
    let field = |i: usize| Some(i64::from(word(block, 16 + 2 * i)?));
    let [left, top, columns, rows, width, height] = [field(0)?, field(1)?, field(2)?, field(3)?, field(4)?, field(5)?];
    if columns < 1 || rows < 1 || width < 2 || height < 2 {
        return None;
    }
    let touched = |start: i32, length: u32, origin: i64, cell: i64, cells: i64| {
        let first = ((i64::from(start) - origin) / cell).clamp(0, cells - 1);
        let end = (i64::from(start) + i64::from(length) - origin + cell - 1) / cell;
        first..end.clamp(first + 1, cells)
    };
    // Each cell counts every colour of the filter once in four pixels.
    let samples = (width * height / 4) as f32;
    let mut histogram = vec![0; STEPS];
    let (mut sum, mut usable) = ([0.0; 3], 0.0);
    let across = touched(area.left, area.width, left, width, columns);
    let mut cells = Cells { columns: across.clone().count(), rgb: vec![] };
    for row in touched(area.top, area.height, top, height, rows) {
        for column in across.clone() {
            let cell = block.get(48 + 48 * (row * columns + column) as usize..)?;
            let mut clipped = false;
            let mut level = [0.0; 4];
            for (i, level) in level.iter_mut().enumerate() {
                let count = f32::from(word(cell, 16 + 2 * i)?).min(samples);
                clipped |= count < samples;
                // The sums leave saturated pixels out.
                *level = long(cell, 4 * i)? as f32 / (samples * WHITE) + (1.0 - count / samples);
            }
            let [r, b, green_r, green_b] = level;
            let rgb = [r, (green_r + green_b) / 2.0, b];
            cells.rgb.push(rgb);
            let luma = (54.0 * rgb[0] + 183.0 * rgb[1] + 19.0 * rgb[2]) / 256.0;
            histogram[((luma * (STEPS - 1) as f32).round() as usize).min(STEPS - 1)] += 1;
            if !clipped {
                (0..3).for_each(|c| sum[c] += rgb[c]);
                usable += 1.0;
            }
        }
    }
    Some((histogram, sum.map(|s| s / f32::max(usable, 1.0)), cells))
}

fn contrast(block: &[u8]) -> Option<f32> {
    let windows = long(block, 8)? as usize;
    let wide = |at: usize| Some(u64::from(long(block, at)?) | (u64::from(long(block, at + 4)?) << 32));
    let (mut edges, mut level) = (0, 0);
    for i in 0..windows {
        level += wide(16 + 32 * i)? & ((1 << 37) - 1);
        edges += wide(24 + 32 * i)? & ((1 << 40) - 1);
    }
    Some(edges as f32 / level.max(1) as f32)
}

/// The same from the SM7150's driver, which measures one window in both directions.
fn window_contrast(block: &[u8]) -> Option<f32> {
    let wide = |i: usize| Some(u64::from(long(block, 48 + 8 * i)?) | (u64::from(long(block, 52 + 8 * i)?) << 32));
    let [level_x, edges_x, level_y, edges_y] = [wide(0)?, wide(1)?, wide(2)?, wide(3)?];
    Some((edges_x + edges_y) as f32 / (level_x + level_y).max(1) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: (u32, u32) = (4624, 2604);
    const HD: (u32, u32) = (1920, 1080);

    fn rect(left: i32, top: i32, width: u32, height: u32) -> Rect {
        Rect { left, top, width, height }
    }

    fn settings(crop: Rect) -> IspSettings<'static> {
        IspSettings {
            black_level: [64.0 / 1023.0; 4],
            exposure_ns: 1e7,
            gain: 2.0,
            digital_gain: 1.0,
            white_balance: [2.0, 1.0, 1.5],
            light: None,
            focus: None,
            colour_matrix: [[1.5, -0.25, -0.25], [-0.5, 2.0, -0.5], [0.0, -1.0, 2.0]],
            lens_shading: None,
            daylight: None,
            tones: None,
            shading_gains: None,
            crop,
            meter: None,
        }
    }

    fn block(blocks: &[Vec<u8>], kind: u16) -> Vec<u8> {
        let found = blocks.iter().find(|b| word(b, 0) == Some(kind)).unwrap();
        assert_eq!((word(found, 2), long(found, 4)), (Some(2), Some(found.len() as u32)));
        found.clone()
    }

    fn blocks(s: &IspSettings) -> Vec<Vec<u8>> {
        [common(&windows(s, WIDE, HD), s.focus, WIDE), encode(s, Driver::Sm7125)].concat()
    }

    fn words(block: &[u8], from: usize, count: usize) -> Vec<u16> {
        (0..count).map(|i| word(block, from + 2 * i).unwrap()).collect()
    }

    #[test]
    fn digital_gain_counts_as_light() {
        let analogue = IspSettings { gain: 8.0, ..settings(rect(0, 0, 4624, 2604)) };
        let digital = IspSettings { digital_gain: 4.0, ..settings(rect(0, 0, 4624, 2604)) };
        assert_eq!(shot(&digital).gain, shot(&analogue).gain);
        assert_eq!(shot(&digital).lux, shot(&analogue).lux);
    }

    #[test]
    fn a_wider_picture_shows_the_middle() {
        let shown = cut(rect(0, 144, 3264, 2160), (3840, 2176));
        assert_eq!(shown, rect(0, 299, 3264, 1849));
        assert_eq!(project(shown, shown, (3840, 2176)), rect(0, 0, 3840, 2176));
        assert_eq!(project(rect(816, 762, 1632, 924), shown, (3840, 2176)), rect(960, 545, 1920, 1087));
    }

    #[test]
    fn settings_have_the_units_of_the_driver() {
        let s = settings(rect(0, 0, 4624, 2600));
        let all = blocks(&s);
        assert_eq!(words(&block(&all, 0x800b), 8, 4), [0, 0, 4624, 2600]);
        // 64 of 1023 is 1025 of 16383, and the rest is stretched to the full range.
        let bls = block(&all, 0x8002);
        assert_eq!((bls.len(), word(&bls, 8), long(&bls, 12)), (32, Some(1025), Some(2185)));
        assert_eq!(words(&block(&all, 1), 8, 4), [1024, 1536, 2048, 0]);
        let ccm = words(&block(&all, 3), 8, 9);
        assert_eq!(ccm, [256, 0x1000 - 128, 0x1000 - 32, 0x1000 - 64, 256, 0x1000 - 32, 0x1000 - 64, 0, 192]);
        let gamma = block(&all, 9);
        assert_eq!(gamma.len(), 776);
        let mut value = 0;
        for i in 0..64 {
            let entry = long(&gamma, 8 + 4 * i).unwrap();
            assert_eq!(entry & 0x3ff, value);
            value += entry >> 10;
            assert_eq!(long(&gamma, 8 + 4 * (128 + i)), Some(entry));
        }
        assert_eq!(value, 1023);
        assert!(all.iter().all(|b| word(b, 0) != Some(0x8004)));
        let data = container(&all.iter().collect::<Vec<_>>());
        assert_eq!((long(&data, 0), long(&data, 4)), (Some(1), Some(data.len() as u32 - 8)));
    }

    #[test]
    fn both_drivers_take_the_same_payload() {
        let s = settings(rect(0, 0, 2016, 1136));
        let a = encode(&s, Driver::Sm7125);
        let p = encode(&s, Driver::Sm7150);
        assert_eq!(a[0], p[0]);
        for (i, id) in [(1, 0x8101), (2, 0x8103), (3, 0x8109)] {
            assert_eq!(word(&p[i], 0), Some(id));
            assert_eq!(a[i][2..], p[i][2..]);
        }
    }

    #[test]
    fn low_gains_keep_highlights_white() {
        let s = IspSettings { white_balance: [0.5, 1.0, 2.0], ..settings(rect(0, 0, 4624, 2600)) };
        let all = blocks(&s);
        assert_eq!(words(&block(&all, 1), 8, 3), [2048, 4096, 1024]);
    }

    /// The rules of the driver's `vfe_pix_place` and `vfe_stats_bf_window_valid`.
    #[test]
    fn the_driver_takes_every_window() {
        for (readout, output) in
            [(WIDE, HD), (WIDE, (1920, 1088)), ((4624, 3468), (640, 480)), ((2576, 1932), (1600, 1200))]
        {
            let (w, h) = readout;
            for (cx, cy) in [(0, 0), (w / 2, h / 2), (w - 1, h - 1), (w / 3, h / 5)] {
                for zoom in [1, 2, 3, 7, 15] {
                    let width = (w / zoom) & !1;
                    let height = ((width * output.1 / output.0) & !1).min(h & !1);
                    let width = if height == h & !1 { (height * output.0 / output.1) & !1 } else { width };
                    let start = |c: u32, own: u32, all: u32| (c.saturating_sub(own / 2)).min(all - own) as i32;
                    let shown = rect(start(cx, width, w), start(cy, height, h), width, height);
                    let meter = rect(shown.left, shown.top, 32, 32);
                    for meter in [None, Some(meter)] {
                        let found = windows(&IspSettings { meter, ..settings(shown) }, readout, output);
                        let c = found.crop;
                        let shape = (c.width * output.1).abs_diff(c.height * output.0);
                        assert!(c.width >= output.0 && c.height >= output.1, "{c:?}");
                        assert!(c.left as u32 + c.width <= w && c.top as u32 + c.height <= h, "{c:?}");
                        assert!(shape <= 2 * output.0, "{c:?} for {output:?}");
                        assert!(w * output.0 / c.width <= 4096, "{c:?}");
                        assert!(c.left <= shown.left && c.top <= shown.top, "{c:?} {shown:?}");
                        let f = found.focus;
                        assert!((f.left as u32 | (f.width / 5)) & 1 == 0 && f.width >= 10 && f.height >= 10);
                        assert!(f.left >= 128 && f.left as u32 + f.width <= w - 128, "{f:?}");
                        assert!(f.top >= 32 && f.top as u32 + f.height <= h - 32, "{f:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_picture_with_more_around_it() {
        let shown = rect(0, 433, 4624, 2601);
        let Windows { crop, meter, .. } = windows(&settings(shown), (4624, 3468), (1440, 1080));
        assert_eq!((crop, meter), (rect(0, 0, 4624, 3468), rect(0, 0, 4624, 3468)));
        assert_eq!(project(shown, crop, (1440, 1080)), rect(0, 135, 1440, 810));
        for (w, h) in [WIDE, (3328, 1872), (3264, 1836)] {
            let shown = rect(0, 0, w, w * 9 / 16);
            let c = windows(&settings(shown), (w, h), (1920, 1088)).crop;
            assert!((c.width * 1088).abs_diff(c.height * 1920) <= 2 * 1920, "{c:?}");
            assert!(c.width * 1000 >= w * 992, "{c:?}");
            let part = project(shown, c, (1920, 1088));
            assert!((part.width * 9).abs_diff(part.height * 16) <= 16 && part.width >= 1916, "{part:?}");
        }
    }

    #[test]
    fn a_deep_zoom_is_finished_later() {
        let shown = rect(1770, 996, 1084, 610);
        let crop = magnified(shown, WIDE, HD);
        assert_eq!((crop.width, crop.height), (2168, 1220));
        let part = project(shown, crop, HD);
        assert!(part.width.abs_diff(960) <= 1 && part.height.abs_diff(540) <= 1, "{part:?}");
        assert!((part.left + 480 - 960).abs() <= 2 && (part.top + 270 - 540).abs() <= 2, "{part:?}");
        assert_eq!(project(rect(0, 0, 4624, 2602), crop, HD), rect(0, 0, 1920, 1080));
    }

    #[test]
    fn switching_off_shading_keeps_the_validated_mesh() {
        assert!(Block::disable(Kind::LensShading, &[]).is_none());
        let plane = vec![1.0; 4];
        let shading =
            LensShading { columns: 2, rows: 2, r: plane.clone(), gr: plane.clone(), gb: plane.clone(), b: plane };
        let enabled = mesh(&shading, None, WIDE, [0.0, 0.0, 1.0, 1.0]);
        let off = Block::disable(Kind::LensShading, std::slice::from_ref(&enabled)).unwrap();
        assert_eq!(words(&off, 0, 2), [0x8004, 1]);
        assert_eq!(off[4..], enabled[4..]);
        assert!(Block::disable(Kind::LensShading, &[off]).is_none());
    }

    #[test]
    fn the_shading_mesh_covers_the_readout() {
        let plane: Vec<f32> = (0..4).flat_map(|_| [1.0, 2.0, 3.0]).collect();
        let shading =
            LensShading { columns: 3, rows: 4, r: plane.clone(), gr: plane.clone(), gb: plane.clone(), b: plane };
        for (readout, view) in [(WIDE, [0.0, 0.125, 1.0, 0.75]), ((2576, 1932), [0.25, 0.0, 0.5, 1.0])] {
            let data = mesh(&shading, None, readout, view);
            assert_eq!((data.len(), data[16]), (1792, 3));
            let [part_x, part_y, x, y] = words(&data, 8, 4).try_into().unwrap();
            let (cell_x, cell_y) = (u32::from(part_x) * 8, u32::from(part_y) * 8);
            assert!(part_x >= 9 && part_y >= 9 && cell_x <= 2048 && cell_y <= 1024);
            assert!(u32::from(x) < cell_x && u32::from(y) < cell_y);
            assert!(2 * (16 * cell_x - u32::from(x)) >= readout.0 && 2 * (12 * cell_y - u32::from(y)) >= readout.1);
            let gain = |column: usize| f32::from(word(&data, 24 + 2 * (6 * 17 + column)).unwrap()) / 1024.0;
            assert!((gain(8) - 2.0).abs() < 0.02, "{}", gain(8));
            assert!((gain(0) - (1.0 + 2.0 * view[0])).abs() < 0.01);
            assert!((gain(16) - (1.0 + 2.0 * (view[0] + view[2]))).abs() < 0.01);
        }
    }

    #[test]
    fn focus_windows_of_a_service_stay_off_the_edges() {
        let grid = |left: u16, top: u16| -> [[u16; 4]; 25] {
            std::array::from_fn(|i| [left + 154 * (i as u16 % 5), top + 156 * (i as u16 / 5), 154, 156])
        };
        assert_eq!(placed(&grid(1618, 1214), WIDE), Some(grid(1618, 1214)));
        assert_eq!(placed(&grid(4624 - 770, 2604 - 780), WIDE), Some(grid(4496 - 770, 2572 - 780)));
        assert_eq!(placed(&grid(0, 0), WIDE), Some(grid(128, 32)));
        let mut overlapping = grid(1618, 1214);
        overlapping[3][0] -= 2;
        assert_eq!(placed(&overlapping, WIDE), None);
        assert_eq!(placed(&grid(0, 0).map(|[x, y, w, h]| [x * 7, y, w, h]), WIDE), None);
    }

    #[test]
    fn no_half_of_the_hardware_is_without_a_focus_window() {
        for (width, height) in HALVED {
            let middle = width as u16 / 2;
            let right = |c: &[u16; 4]| c[0] + c[2] / 2 > middle;
            for (start, moved) in [(128, 1), (middle - 678, 1), (middle - 200, 0), (middle + 2, 1)] {
                let grid: [[u16; 4]; 25] =
                    std::array::from_fn(|i| [start + 82 * (i as u16 % 5), 400 + 82 * (i as u16 / 5), 82, 82]);
                let mut cells = grid;
                in_both_halves(&mut cells, middle);
                let count = cells.iter().filter(|c| right(c)).count();
                assert!((1..25).contains(&count), "{width}x{height} {start}");
                assert_eq!(cells.iter().zip(&grid).filter(|(a, b)| a != b).count(), moved);
                assert!(placed(&cells, (width, height)).is_some_and(|again| again == cells), "{cells:?}");
            }
        }
    }

    #[test]
    fn a_service_places_the_focus_window_inside_the_readout() {
        let block = |words: [u16; 4]| {
            let block = Block::new(Kind::FocusWindow).longs([0xbaf, 0]).words(words).finish(FOCUS_BLOCK);
            FocusWindows::Block(block.try_into().unwrap())
        };
        let taken = |words| chosen(&block(words), (2016, 1136)).is_some();
        assert!(taken([152, 36, 1007, 567]) && taken([984, 564, 1007, 567]));
        for bad in [[150, 36, 99, 99], [152, 34, 99, 99], [152, 36, 1008, 99], [152, 36, 99, 568], [1900, 36, 99, 99]] {
            assert!(!taken(bad), "{bad:?}");
        }
        assert_eq!(chosen(&FocusWindows::Block([0; FOCUS_BLOCK]), (2016, 1136)), None);
    }

    fn statistics(cells: [([u32; 4], [u16; 4]); 4]) -> Vec<u8> {
        let mut light = Block::new(Kind::LightStats(Driver::Sm7125)).longs([0, 0]).words([0, 0, 2, 2, 4, 4]);
        light = light.words([0; 10]);
        for (sums, counts) in cells {
            light = light.longs(sums).words(counts).words([0; 12]);
        }
        let focus = Block::new(Kind::FocusStats).longs([1, 0]).longs([1000, 4 << 7, 250, 0, 0, 0, 0, 0]);
        container(&[
            &[0x0002_8004u32, 16, 0, 0].map(u32::to_le_bytes).concat(),
            &light.finish(48 + 4 * 48),
            &focus.finish(48),
        ])
    }

    /// The rules of `camss_params_baf` in the driver of the SM7150.
    #[test]
    fn one_focus_window_with_its_filters() {
        let list = |values: Vec<f64>| Tree::List(values.into_iter().map(Tree::Number).collect());
        let filter = |first: i32| list((first..first + 30).map(f64::from).collect());
        let filters = |vertical| {
            let all = [("horizontal", filter(-5)), ("vertical", vertical), ("input", list(vec![1.0]))];
            Tree::Members(all.into_iter().map(|(name, tree)| (name.into(), tree)).collect())
        };
        let known = filters(filter(3));
        let (w, h) = (2016, 1136);
        for window in [rect(0, 0, 2, 2), rect(0, 0, w, h), rect(504, 284, 1008, 568), rect(1990, 1130, 20, 6)] {
            let data = focus(&known, window, (w, h)).unwrap();
            assert_eq!((data.len(), word(&data, 0)), (280, Some(0x800a)));
            let [left, top, width, height] = <[u16; 4]>::try_from(words(&data, 16, 4)).unwrap().map(u32::from);
            assert!(left >= 152 && top >= 36 && (left | top) & 1 == 0 && width & height & 1 == 1, "{window:?}");
            assert!(width >= 11 && height >= 7 && width <= w / 2 && height <= h / 2, "{window:?}");
            assert!(left + width <= w - 24 && top + height <= h - 4, "{window:?}");
        }
        let data = focus(&known, rect(504, 284, 1008, 568), (w, h)).unwrap();
        assert_eq!((data[24], data[25], data[26]), (0, 0, 0));
        assert_eq!((words(&data, 40, 2), data[60]), (vec![0xfffb, 0xfffc], 5));
        assert_eq!((words(&data, 64, 1), data[84]), (vec![3], 13));
        assert_eq!((long(&data, 88), data[92], data[108], word(&data, 110)), (Some(6), 8, 24, Some(7)));
        assert_eq!((long(&data, 120), data[124]), (Some(14), 16));
        assert!(focus(&filters(list(vec![1.0; 29])), rect(0, 0, w, h), (w, h)).is_err());
    }

    #[test]
    fn statistics_of_the_whole_readout() {
        let mut data = statistics([([16383, 8192, 4 * 4096, 4 * 4096], [4; 4]); 4]);
        data[24..26].copy_from_slice(&0x8007u16.to_le_bytes());
        let sharpness = [1000, 0, 100, 0, 3000, 0, 300, 0];
        let focus = Block::new(Kind::FocusStats).longs([0; 10]).longs(sharpness).finish(80);
        data.truncate(24 + 48 + 4 * 48);
        data.extend(focus);
        let size = data.len() as u32 - 8;
        data[4..8].copy_from_slice(&size.to_le_bytes());
        let stats = decode(&data, 7, rect(0, 0, 8, 8), true).unwrap();
        assert!((stats.mean_rgb[0] - 0.25).abs() < 1e-3);
        assert_eq!(stats.sharpness, 0.1);
    }

    #[test]
    fn statistics_are_read() {
        let full = [4; 4];
        let grey = ([16383, 8192, 4 * 4096, 4 * 4096], full);
        let clipped = ([0, 0, 0, 0], [0, 4, 0, 0]);
        let data = statistics([grey, grey, clipped, ([0; 4], full)]);
        let top = decode(&data, 7, rect(0, 0, 8, 4), false).unwrap();
        assert_eq!((top.sequence, top.luma_histogram.iter().sum::<u32>()), (7, 2));
        assert!((top.mean_rgb[0] - 0.25).abs() < 1e-3 && (top.mean_rgb[2] - 0.125).abs() < 1e-3);
        assert!((top.mean_luma().unwrap() - 0.241).abs() < 2e-3, "{:?}", top.mean_luma());
        assert_eq!(top.sharpness, 0.25);
        assert_eq!((top.cells.columns, top.cells.rgb.len()), (2, 2));
        assert!((top.cells.rgb[1][2] - 0.125).abs() < 1e-3);
        // Saturated pixels are missing in the sums, but count as white.
        let bottom = decode(&data, 7, rect(1, 5, 2, 2), false).unwrap();
        assert!((bottom.mean_luma().unwrap() - 237.0 / 256.0).abs() < 1e-2);
        assert_eq!(bottom.mean_rgb, [0.0; 3]);
        for end in [0, 7, 20, 60, data.len() - 1] {
            assert!(decode(&data[..end], 7, rect(0, 0, 8, 8), false).is_none(), "{end} bytes");
        }
    }

    #[test]
    fn the_focus_filters_pass_their_band() {
        let words = focus_filter();
        assert_eq!(words[..5], words[5..10]);
        let slot = |i: usize| f64::from((words[i / 2] >> (i % 2 * 16)) as u16 as i16) / 16384.0;
        let stages = [([0, 1, 2], [4, 5]), ([6, 7, 3], [8, 9])].map(|(b, a)| (b.map(slot), a.map(slot)));
        let passed = |cycles: f64| {
            let wave = (0..4000).map(|i| (std::f64::consts::TAU * cycles * f64::from(i)).cos());
            let (mut old, mut most) = ([[0.0; 4]; 2], 0.0_f64);
            for (i, mut v) in wave.enumerate() {
                for ((b, a), [x1, x2, y1, y2]) in stages.iter().zip(&mut old) {
                    let y = b[0] * v + b[1] * *x1 + b[2] * *x2 + a[0] * *y1 + a[1] * *y2;
                    (*x1, *x2, *y1, *y2) = (v, *x1, y, *y1);
                    v = y;
                }
                if i > 1000 {
                    most = most.max(v.abs());
                }
            }
            most
        };
        assert!((passed(FOCUS_BAND.0.into()) - 1.0).abs() < 0.02, "{}", passed(FOCUS_BAND.0.into()));
        assert!(passed(0.0) < 0.001 && passed(0.01) < 0.05 && passed(0.4) < 0.05);
    }
}
