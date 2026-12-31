//! The image processor (IFE) in Qualcomm's Titan 170 camera block, used through the settings
//! and statistics nodes of an extended CAMSS driver. Mainline has no such nodes yet.
//!
//! Both nodes carry the generic container of `linux/v4l2-isp.h`. The blocks and their units
//! are those of the driver's `qcom-camss-config.h`, version 1.

use crate::{
    stock::{
        block::Block,
        ife::{change_shading, ife, shading_mesh, LENS_SHADING},
        temperature, Shot, Tree,
    },
    Error, FocusWindows, IspSettings, RawStatistics, Result, ShadingMesh, FOCUS_BLOCK,
};
use parfocal_3a::{light_index, FrameStats, LensShading};
use parfocal_v4l2::{BayerOrder, FourCc, MbusFormat, MetaQueue, Rect};
use std::{collections::VecDeque, path::Path, sync::Arc};

const SETTINGS: FourCc = FourCc(u32::from_le_bytes(*b"QCIP"));
const STATISTICS: FourCc = FourCc(u32::from_le_bytes(*b"QCIS"));
const VERSION: u32 = 1;
/// The processor works with 14 bits, whatever the sensor sends.
const WHITE: f32 = 16383.0;
/// Pixels in a line that the scaler can send on.
const LONGEST_LINE: u32 = 4096;
/// Focus windows in each direction.
const FOCUS_GRID: u32 = 5;
/// Nodes of the lens shading mesh.
const MESH: (u32, u32) = (17, 13);

/// Whether the driver can measure this readout. It has settings for these alone, and says
/// so only when the stream starts.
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

/// The parts of the readout that the processor shows and measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Windows {
    /// It fills the delivered picture.
    crop: Rect,
    /// For exposure and white balance.
    meter: Rect,
    focus: Rect,
}

/// The processor's two queues, and what it was told.
pub(crate) struct Titan170 {
    settings: MetaQueue,
    statistics: MetaQueue,
    /// Sizes of the readout and of the delivered picture.
    readout: (u32, u32),
    output: (u32, u32),
    /// Size of the final picture. A second processor may cut out its shape and enlarge it.
    picture: (u32, u32),
    /// The driver is that of the SM7150. It always delivers the whole readout, measures the
    /// focus in one window, and has other numbers for some blocks.
    whole: bool,
    /// The part of the sensor's whole view that the readout shows: left, top, width, height.
    view: [f32; 4],
    /// The last content of each block. The driver keeps what an update leaves out.
    sent: Vec<Vec<u8>>,
    /// On the way to the driver, which takes one update at a time.
    pending: Option<(Windows, Shot)>,
    wanted: Option<Windows>,
    /// Updates with the first frame that has them, oldest first.
    applied: VecDeque<(u32, (Windows, Shot))>,
    stock: Option<Stock>,
    /// Statistics as they came, oldest first.
    raw: VecDeque<RawStatistics>,
}

/// The manufacturer's tuning, and who applies the colours in it.
pub(crate) struct Stock {
    pub tree: Arc<Tree>,
    /// There is no second processor behind this one.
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

    /// Send what changed. While the driver still works on an update this does nothing, so
    /// call it for every frame with the newest settings.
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
        let mut blocks = if self.whole {
            let filters = self.stock.as_ref().and_then(|stock| stock.tree.member("ife")?.member("focus"));
            let own = filters.map(|filters| focus(filters, windows.focus, self.readout)).transpose()?;
            settings.focus.and_then(|focus| chosen(focus, self.readout)).or(own).into_iter().collect()
        } else {
            common(&windows, settings.focus, self.readout)
        };
        blocks.extend(match &self.stock {
            Some(stock) => ife(&stock.tree, &shot, stock.alone, self.readout)?,
            None => encode(settings),
        });
        // The manufacturer's tuning can have its own, which changes with the light.
        let shaded = blocks.iter_mut().find(|block| block.starts_with(&LENS_SHADING.to_le_bytes()));
        match (shaded, settings.shading_gains, settings.lens_shading) {
            (Some(block), Some(gains), _) => change_shading(block, gains),
            (None, _, Some(shading)) => blocks.push(mesh(shading, self.readout, self.view)),
            _ => {}
        }
        if self.whole {
            blocks.iter_mut().for_each(|block| renumber(block));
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

    /// Find out which updates took effect.
    fn reap(&mut self) -> Result<()> {
        while let Some(first) = self.settings.receive(|sequence, _| sequence)? {
            if let Some(update) = self.pending.take() {
                self.applied.push_back((first, update));
            }
            // More than frames can wait for their turn.
            if self.applied.len() > 8 {
                self.applied.pop_front();
            }
        }
        Ok(())
    }

    /// The windows and the light that a frame was processed for.
    pub fn update_of(&mut self, sequence: u32) -> Result<Option<(Windows, Shot)>> {
        self.reap()?;
        let known = self.applied.iter().rev().find(|(first, _)| *first <= sequence).or(self.applied.front());
        Ok(known.map(|(_, update)| *update))
    }

    /// Where the final picture of a frame shows `part` of the readout.
    pub fn locate(&mut self, sequence: u32, part: Rect) -> Result<Rect> {
        let whole = Rect { left: 0, top: 0, width: self.picture.0, height: self.picture.1 };
        Ok(self.update_of(sequence)?.map_or(whole, |(w, _)| {
            let crop = if self.picture.0 > self.output.0 { cut(w.crop, self.picture) } else { w.crop };
            project(part, crop, self.picture)
        }))
    }

    /// The part of the readout that fills the delivered picture of a frame.
    pub fn shown(&mut self, sequence: u32) -> Result<Rect> {
        let whole = Rect { left: 0, top: 0, width: self.readout.0, height: self.readout.1 };
        Ok(self.update_of(sequence)?.map_or(whole, |(w, _)| w.crop))
    }

    /// Measurements of a frame, or `None` when there are none yet. Frames that were
    /// measured in another place than the last settings ask for are left out.
    pub fn take_statistics(&mut self) -> Result<Option<FrameStats>> {
        let read = |sequence, data: &[u8]| RawStatistics { sequence, data: data.to_vec() };
        while let Some(raw) = self.statistics.receive(read)? {
            let sequence = raw.sequence;
            self.statistics.offer()?;
            // The driver marks a frame without measurements as damaged.
            if raw.data.is_empty() {
                continue;
            }
            // Nobody may want them.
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

/// `part` of the readout in pixels of a picture that shows `crop`. If it does not fit there,
/// its middle in the same shape.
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
    // Cells of whole pixel pairs. The driver refuses windows outside the readout.
    let cell = |length: u32| even(length / FOCUS_GRID).max(2);
    let (width, height) = (cell(focus.width) * FOCUS_GRID, cell(focus.height) * FOCUS_GRID);
    let start = |at: i32, all: u32, length: u32| even((at.max(0) as u32).min(all.saturating_sub(length))) as i32;
    let focus =
        Rect { left: start(focus.left, readout.0, width), top: start(focus.top, readout.1, height), width, height };
    Windows { crop, meter: settings.meter.unwrap_or(shown), focus }
}

/// `shown` with enough around it for the shape of the output.
fn shaped(shown: Rect, readout: (u32, u32), output: (u32, u32)) -> Rect {
    let side = |own: u32, other: u32, shape: (u32, u32), all: u32| own.max((other * shape.0 / shape.1) & !1).min(all);
    let mut width = side(shown.width, shown.height, output, readout.0);
    let mut height = side(shown.height, shown.width, (output.1, output.0), readout.1);
    // The readout may end before that. The driver wants the exact shape, so lose an edge.
    width = width.min((height * output.0).div_ceil(output.1).next_multiple_of(2));
    height = height.min((width * output.1).div_ceil(output.0).next_multiple_of(2));
    around(shown, (width, height), readout)
}

/// A part of the readout with this size and the middle of `shown`, if there is room for it.
fn around(shown: Rect, (width, height): (u32, u32), readout: (u32, u32)) -> Rect {
    let start = |at: i32, length: u32, own: u32, all: u32| {
        (at + (length / 2) as i32 - (own / 2) as i32).clamp(0, all.saturating_sub(own) as i32) & !1
    };
    let (left, top) =
        (start(shown.left, shown.width, width, readout.0), start(shown.top, shown.height, height, readout.1));
    Rect { left, top, width, height }
}

/// The part of the readout that the processor can deliver for `shown`. It only makes
/// pictures smaller, so a deep zoom gets more than was asked for.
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

/// The light that these settings are for.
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
    Shot {
        gain: f64::from(s.gain).max(1.0),
        lux: light_index(s.exposure_ns, s.gain.into()),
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

/// What to show and to measure.
fn common(windows: &Windows, focus: Option<&FocusWindows>, readout: (u32, u32)) -> Vec<Vec<u8>> {
    let rect = |r: Rect| [r.left as u16, r.top as u16, r.width as u16, r.height as u16];
    let cell = (windows.focus.width / FOCUS_GRID, windows.focus.height / FOCUS_GRID);
    let own = || {
        let cells = std::array::from_fn(|i| {
            let (column, row) = (i as i32 % FOCUS_GRID as i32, i as i32 / FOCUS_GRID as i32);
            let (left, top) = (windows.focus.left + column * cell.0 as i32, windows.focus.top + row * cell.1 as i32);
            rect(Rect { left, top, width: cell.0, height: cell.1 })
        });
        (cells, FOCUS_FILTER)
    };
    // The driver refuses windows outside the readout, and with them all other settings.
    let fits = |start: u16, length: u16, all: u32| u32::from(start) + u32::from(length) <= all;
    let inside = |c: &[u16; 4]| fits(c[0], c[2], readout.0) && fits(c[1], c[3], readout.1);
    let (cells, filter) = match focus {
        Some(FocusWindows::Cells { cells, filter }) if cells.iter().all(inside) => (*cells, *filter),
        _ => own(),
    };
    vec![
        Block::new(0x800b).words(rect(windows.crop)).finish(16),
        Block::new(0x800a).words(cells.into_iter().flatten()).longs(filter).finish(256),
    ]
}

/// The number that the SM7150's driver has for a block, which has the same content.
fn renumber(block: &mut [u8]) {
    // The others count from 0x8000 in both drivers.
    if block[1] == 0 {
        block[1] = 0x81;
    }
}

/// The block of a service for the focus, if the driver will take it. It refuses a window outside of
/// this part of the readout, and with it all other settings.
fn chosen(focus: &FocusWindows, readout: (u32, u32)) -> Option<Vec<u8>> {
    let FocusWindows::Block(block) = focus else { return None };
    let word = |at: usize| u32::from(u16::from_le_bytes([block[at], block[at + 1]]));
    let header = block[..8] == Block::new(0x800a).finish(FOCUS_BLOCK)[..8];
    let [left, top, width, height] = [16, 18, 20, 22].map(word);
    let inside = left >= 152 && top >= 36 && left + width <= readout.0 - 24 && top + height <= readout.1 - 4;
    let small = (11..readout.0 / 2).contains(&width) && (7..readout.1 / 2).contains(&height);
    (header && inside && small).then(|| block.to_vec())
}

/// One focus window with a filter for each direction, as the SM7150's driver takes it.
fn focus(filters: &Tree, window: Rect, readout: (u32, u32)) -> Result<Vec<u8>> {
    // The filters need this distance from the edges and at most half of the readout.
    let side = |start: i32, length: u32, least: u32, all: u32, end: u32| {
        let length = length.clamp(16, all / 2) & !1;
        let start = (start.max(0) as u32).clamp(least, all - end - length);
        [(start & !1) as u16, (length - 1) as u16]
    };
    let [left, width] = side(window.left, window.width, 152, readout.0, 24);
    let [top, height] = side(window.top, window.height, 36, readout.1, 4);
    let numbers = |name: &str| -> Result<Vec<f64>> { Ok(filters.get(name)?.numbers()?) };
    let input = numbers("input")?;
    let mut block = Block::new(0x800a).longs([1, 0]).words([left, top, width, height]);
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

/// The blocks that make the picture without the manufacturer's tuning. The hardware counts
/// green, blue, red.
fn encode(s: &IspSettings) -> Vec<Vec<u8>> {
    const GBR: [usize; 3] = [1, 2, 0];
    // One black level for all colours, and white stays white after it.
    let black = (s.black_level.iter().sum::<f32>() / 4.0).clamp(0.0, 0.5);
    let scale = (2048.0 / (1.0 - black)).round() as u32;
    let mut blocks = vec![Block::new(0x8002).words([(black * WHITE).round() as u16, 0]).longs([scale]).finish(32)];

    // A gain below 1 would turn clipped highlights pink.
    let least = s.white_balance.into_iter().fold(1.0, f32::min).max(0.01);
    let gain = |c: usize| (s.white_balance[c] / least * s.digital_gain * 1024.0).round().clamp(0.0, 32763.0);
    blocks.push(Block::new(1).words(GBR.map(|c| gain(c) as u16)).finish(32));

    let coefficients = GBR.into_iter().flat_map(|column| {
        GBR.map(|row| (s.colour_matrix[row][column] * 128.0).round().clamp(-2048.0, 2047.0) as i16 as u16 & 0xfff)
    });
    blocks.push(Block::new(3).words(coefficients).finish(40));

    let knot = |i: u32| (srgb(i as f32 / 64.0) * 1023.0).round() as u32;
    let curve = (0..64).map(|i| knot(i) | ((knot(i + 1) - knot(i)) << 10));
    blocks.push(Block::new(9).longs(curve.clone().chain(curve.clone()).chain(curve)).finish(776));
    blocks
}

/// Two band filters with their noise limits, as this chip's Android camera sets them.
#[rustfmt::skip]
const FOCUS_FILTER: [u32; 12] = [0x925, 0xf6dbf6db, 0xd2495f04, 0x925, 0xd2495f04, 0x925, 0xf6dbf6db, 0xd2495f04, 0x925, 0xd2495f04, 0x320, 0x320];

fn srgb(linear: f32) -> f32 {
    if linear <= 0.003_130_8 {
        12.92 * linear
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

/// The shading gains on the hardware's mesh, which is laid over the readout.
fn mesh(shading: &LensShading, readout: (u32, u32), view: [f32; 4]) -> Vec<u8> {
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
    let gains = [&shading.r, &shading.gr, &shading.gb, &shading.b].into_iter().flat_map(|plane| {
        (0..MESH.0 * MESH.1).map(move |i| {
            let x = node(i % MESH.0, cell_x, offset_x, readout.0, view[0], view[2]);
            let y = node(i / MESH.0, cell_y, offset_y, readout.1, view[1], view[3]);
            (interpolated(plane, (shading.columns, shading.rows), x, y) * 1024.0).round().clamp(1024.0, 8191.0) as u16
        })
    });
    let geometry = [part_x, part_y, offset_x, offset_y].map(|v| v as u16);
    Block::new(LENS_SHADING).words(geometry).words([FACTOR as u16, 0, 0, 0]).words(gains).finish(1792)
}

/// A value between the points of a grid, for a position from 0 to 1 in both directions.
fn interpolated(plane: &[f32], (columns, rows): (usize, usize), x: f32, y: f32) -> f32 {
    let split = |at: f32, points: usize| {
        let at = at.clamp(0.0, 1.0) * (points - 1) as f32;
        let first = (at as usize).min(points - 2);
        (first, at - first as f32)
    };
    let ((column, fx), (row, fy)) = (split(x, columns), split(y, rows));
    let line = |row: usize| {
        let i = row * columns + column;
        plane[i] + (plane[i + 1] - plane[i]) * fx
    };
    line(row) + (line(row + 1) - line(row)) * fy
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
        match (word(block, 0)?, whole) {
            // The SM7150's 0x8001 counts saturated pixels, too.
            (0x8001, false) | (0x8007, true) => light = Some(grid(block, area)?),
            (0x8006, false) => sharpness = contrast(block)?,
            (0x8006, true) => sharpness = window_contrast(block)?,
            _ => {}
        }
        rest = after;
    }
    let (luma_histogram, mean_rgb) = light?;
    Some(FrameStats { sequence, luma_histogram, mean_rgb, sharpness })
}

fn word(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn long(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Brightness steps for the means of the grid's cells. Finer than for single pixels,
/// because the mean of a dark cell is not rounded.
const STEPS: usize = 1024;

/// Histogram and mean colour of the cells that touch `area`.
fn grid(block: &[u8], area: Rect) -> Option<(Vec<u32>, [f32; 3])> {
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
    for row in touched(area.top, area.height, top, height, rows) {
        for column in touched(area.left, area.width, left, width, columns) {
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
            let luma = (54.0 * rgb[0] + 183.0 * rgb[1] + 19.0 * rgb[2]) / 256.0;
            histogram[((luma * (STEPS - 1) as f32).round() as usize).min(STEPS - 1)] += 1;
            if !clipped {
                (0..3).for_each(|c| sum[c] += rgb[c]);
                usable += 1.0;
            }
        }
    }
    Some((histogram, sum.map(|s| s / f32::max(usable, 1.0))))
}

/// Contrast in the focus windows, relative to their brightness.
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
        [common(&windows(s, WIDE, HD), s.focus, WIDE), encode(s)].concat()
    }

    fn words(block: &[u8], from: usize, count: usize) -> Vec<u16> {
        (0..count).map(|i| word(block, from + 2 * i).unwrap()).collect()
    }

    #[test]
    fn a_wider_picture_shows_the_middle() {
        // The Galaxy A52's front camera in 4K.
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
        // The green column first, each with its share for green, blue and red.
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
                        // The picture still contains what was asked for.
                        assert!(c.left <= shown.left && c.top <= shown.top, "{c:?} {shown:?}");
                        let f = found.focus;
                        assert!((f.left as u32 | (f.width / 5)) & 1 == 0 && f.width >= 10 && f.height >= 10);
                        assert!(f.left as u32 + f.width <= w && f.top as u32 + f.height <= h, "{f:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_picture_with_more_around_it() {
        // 16:9 from a program that only makes 4:3.
        let shown = rect(0, 433, 4624, 2601);
        let crop = windows(&settings(shown), (4624, 3468), (1440, 1080)).crop;
        assert_eq!(crop, rect(0, 0, 4624, 3468));
        assert_eq!(project(shown, crop, (1440, 1080)), rect(0, 135, 1440, 810));
        // 1080 lines from a program with 1088, for which the readouts have too few lines.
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
        // The processor delivers 2170 columns at least, twice as many as were asked for.
        let shown = rect(1770, 996, 1084, 610);
        let crop = magnified(shown, WIDE, HD);
        assert_eq!((crop.width, crop.height), (2168, 1220));
        let part = project(shown, crop, HD);
        assert!(part.width.abs_diff(960) <= 1 && part.height.abs_diff(540) <= 1, "{part:?}");
        assert!((part.left + 480 - 960).abs() <= 2 && (part.top + 270 - 540).abs() <= 2, "{part:?}");
        // While the processor still shows less than asked for, that is all there is.
        assert_eq!(project(rect(0, 0, 4624, 2602), crop, HD), rect(0, 0, 1920, 1080));
    }

    #[test]
    fn the_shading_mesh_covers_the_readout() {
        // Gains rise from left to right over the whole sensor.
        let plane: Vec<f32> = (0..4).flat_map(|_| [1.0, 2.0, 3.0]).collect();
        let shading =
            LensShading { columns: 3, rows: 4, r: plane.clone(), gr: plane.clone(), gb: plane.clone(), b: plane };
        for (readout, view) in [(WIDE, [0.0, 0.125, 1.0, 0.75]), ((2576, 1932), [0.25, 0.0, 0.5, 1.0])] {
            let data = mesh(&shading, readout, view);
            assert_eq!((data.len(), data[16]), (1792, 3));
            let [part_x, part_y, x, y] = words(&data, 8, 4).try_into().unwrap();
            let (cell_x, cell_y) = (u32::from(part_x) * 8, u32::from(part_y) * 8);
            assert!(part_x >= 9 && part_y >= 9 && cell_x <= 2048 && cell_y <= 1024);
            assert!(u32::from(x) < cell_x && u32::from(y) < cell_y);
            assert!(2 * (16 * cell_x - u32::from(x)) >= readout.0 && 2 * (12 * cell_y - u32::from(y)) >= readout.1);
            // The middle column is in the middle of the readout.
            let gain = |column: usize| f32::from(word(&data, 24 + 2 * (6 * 17 + column)).unwrap()) / 1024.0;
            assert!((gain(8) - 2.0).abs() < 0.02, "{}", gain(8));
            assert!((gain(0) - (1.0 + 2.0 * view[0])).abs() < 0.01);
            assert!((gain(16) - (1.0 + 2.0 * (view[0] + view[2]))).abs() < 0.01);
        }
    }

    #[test]
    fn a_service_places_the_focus_window_inside_the_readout() {
        let block = |words: [u16; 4]| {
            let block = Block::new(0x800a).longs([0xbaf, 0]).words(words).finish(FOCUS_BLOCK);
            FocusWindows::Block(block.try_into().unwrap())
        };
        let taken = |words| chosen(&block(words), (2016, 1136)).is_some();
        assert!(taken([152, 36, 1007, 567]) && taken([984, 564, 1007, 567]));
        for bad in [[150, 36, 99, 99], [152, 34, 99, 99], [152, 36, 1008, 99], [152, 36, 99, 568], [1900, 36, 99, 99]] {
            assert!(!taken(bad), "{bad:?}");
        }
        assert_eq!(chosen(&FocusWindows::Block([0; FOCUS_BLOCK]), (2016, 1136)), None);
    }

    /// Statistics as the driver packs them: a grid of 2x2 cells of 4x4 pixels, one window.
    fn statistics(cells: [([u32; 4], [u16; 4]); 4]) -> Vec<u8> {
        let mut light = Block::new(0x8001).longs([0, 0]).words([0, 0, 2, 2, 4, 4]);
        light = light.words([0; 10]);
        for (sums, counts) in cells {
            light = light.longs(sums).words(counts).words([0; 12]);
        }
        let focus = Block::new(0x8006).longs([1, 0]).longs([1000, 4 << 7, 250, 0, 0, 0, 0, 0]);
        container(&[&Block::new(0x8004).finish(16), &light.finish(48 + 4 * 48), &focus.finish(48)])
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
        // Not the second green, and no tone curve. Then the coefficients and their shift.
        assert_eq!((data[24], data[25], data[26]), (0, 0, 0));
        assert_eq!((words(&data, 40, 2), data[60]), (vec![0xfffb, 0xfffc], 5));
        assert_eq!((words(&data, 64, 1), data[84]), (vec![3], 13));
        // The threshold, the table and the gain of both.
        assert_eq!((long(&data, 88), data[92], data[108], word(&data, 110)), (Some(6), 8, 24, Some(7)));
        assert_eq!((long(&data, 120), data[124]), (Some(14), 16));
        assert!(focus(&filters(list(vec![1.0; 29])), rect(0, 0, w, h), (w, h)).is_err());
    }

    #[test]
    fn statistics_of_the_whole_readout() {
        let mut data = statistics([([16383, 8192, 4 * 4096, 4 * 4096], [4; 4]); 4]);
        // Header, one other block, then the grid.
        data[24..26].copy_from_slice(&0x8007u16.to_le_bytes());
        let sharpness = [1000, 0, 100, 0, 3000, 0, 300, 0];
        let focus = Block::new(0x8006).longs([0; 10]).longs(sharpness).finish(80);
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
        // Saturated pixels are missing in the sums, but count as white.
        let bottom = decode(&data, 7, rect(1, 5, 2, 2), false).unwrap();
        assert!((bottom.mean_luma().unwrap() - 237.0 / 256.0).abs() < 1e-2);
        assert_eq!(bottom.mean_rgb, [0.0; 3]);
        for end in [0, 7, 20, 60, data.len() - 1] {
            assert!(decode(&data[..end], 7, rect(0, 0, 8, 8), false).is_none(), "{end} bytes");
        }
    }
}
