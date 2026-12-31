//! Capture on Qualcomm CAMSS: sensor, optional bridge, CSIPHY, CSID, VFE, video node. The
//! VFE stores raw frames through its raw dump interface (RDI). With an extended driver it
//! can also process them on its pixel path (PIX).

use crate::{
    ipe::{Ipe, Program},
    phase::{self, Phase},
    photo::Photo,
    raws::{self, Raws},
    stock::Tree,
    titan170::{self, Stock, Titan170, Windows},
    ControlTiming, Error, FrameControls, HardwareIspBackend, IspSettings, PhaseFrame, PipelineBackend, RawStatistics,
    Result, SensorMode, SensorState, ShadingMesh, StreamConfig, StreamUse,
};
use parfocal_3a::FrameStats;
use parfocal_discovery::{Camera, MediaGraph};
use parfocal_v4l2::{
    control, function, selection, BayerOrder, BufferPool, DmaBuf, FourCc, Frame, Link, MbusFormat, MediaDevice, PadId,
    PixelFormat, Rect, Subdev, VideoNode, Which,
};
use std::{
    collections::HashSet,
    os::fd::{AsFd, BorrowedFd},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// The media device, shared by every camera on it so that two can stream at once.
/// It stays reserved against other programs, including libcamera, until dropped.
#[derive(Debug)]
pub struct CamssDevice {
    media: MediaDevice,
    /// The links as they were found.
    original: Vec<Link>,
    /// Entities that a configured stream owns.
    in_use: Mutex<HashSet<u32>>,
}

impl CamssDevice {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        let media = MediaDevice::open(path)?;
        media.lock().map_err(|e| match e.errno() {
            Some(libc::EAGAIN | libc::EACCES) => Error::Busy(format!("another program uses {}", path.display())),
            _ => e.into(),
        })?;
        let original = media.topology()?.links;
        Ok(Arc::new(Self { media, original, in_use: Mutex::default() }))
    }

    /// Give up a stream's entities. The last stream puts the links back, because an
    /// earlier one could pull a link out from under a camera that still runs.
    fn release(&self, entities: &[u32]) -> Result<()> {
        let mut in_use = self.in_use();
        in_use.retain(|entity| !entities.contains(entity));
        if !in_use.is_empty() {
            return Ok(());
        }
        let now = self.media.topology()?.links;
        let changed = |enable| {
            let now = &now;
            self.original.iter().filter(move |old| {
                let same = now.iter().find(|l| (l.source, l.sink) == (old.source, old.sink));
                old.enabled() == enable && same.is_some_and(|l| l.enabled() != enable)
            })
        };
        // Free the inputs first, since most of them take only one link.
        for (link, enable) in changed(false).map(|l| (l, false)).chain(changed(true).map(|l| (l, true))) {
            self.media.setup_link(link, enable)?;
        }
        Ok(())
    }

    fn in_use(&self) -> MutexGuard<'_, HashSet<u32>> {
        // The set stays valid when a holder panics: every change is a single call.
        self.in_use.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the VFE makes of the sensor's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Raw,
    Processed,
}

/// Links from a sensor to a video node, avoiding the entities in `busy`.
pub fn route(graph: &MediaGraph, sensor: u32, output: Output, busy: &HashSet<u32>) -> Option<Vec<Link>> {
    walk(graph, sensor, output, busy, 8)
}

fn walk(graph: &MediaGraph, entity: u32, output: Output, busy: &HashSet<u32>, depth: u32) -> Option<Vec<Link>> {
    let depth = depth.checked_sub(1)?;
    let name = &graph.entities.get(&entity)?.name;
    graph.outgoing(entity).find_map(|link| {
        let sink = graph.entities.get(&link.sink.entity)?;
        let fits = match (name.strip_prefix("msm_csid"), output) {
            // Source pad 1 of CSID n carries virtual channel 0 to the first RDI of VFE n.
            (Some(n), Output::Raw) => link.source.index == 1 && sink.name == format!("msm_vfe{n}_rdi0"),
            (Some(n), Output::Processed) => sink.name == format!("msm_vfe{n}_pix"),
            // The statistics node hangs on the pixel path too.
            (None, _) => !name.starts_with("msm_vfe") || sink.name.contains("_video"),
        };
        if busy.contains(&sink.id) || !fits {
            return None;
        }
        let rest = match sink.function {
            function::VIDEO_IO => vec![],
            _ => walk(graph, sink.id, output, busy, depth)?,
        };
        Some([vec![*link], rest].concat())
    })
}

/// Enabled links that touch the route but are not part of it. A CSID starts every
/// output that is linked, and most inputs accept only one link.
pub fn conflicts<'a>(graph: &'a MediaGraph, route: &'a [Link]) -> impl Iterator<Item = &'a Link> {
    let on_route = |entity| route.iter().any(|l| l.source.entity == entity || l.sink.entity == entity);
    graph.links.iter().filter(move |l| {
        l.enabled()
            && !l.immutable()
            && (on_route(l.source.entity) || on_route(l.sink.entity))
            && !route.iter().any(|r| (r.source, r.sink) == (l.source, l.sink))
    })
}

/// Sensor modes, best first.
pub fn rank_modes(mut modes: Vec<(MbusFormat, Rect)>, stream: StreamUse) -> Vec<(MbusFormat, Rect)> {
    let area = |m: &(MbusFormat, Rect)| u64::from(m.0.width) * u64::from(m.0.height);
    modes.sort_by_key(area);
    // A preview may lose a fifth of the width. The binned mode of the S5KGW1P reads 4000 of
    // 4624 columns, and its full view has eight times as many pixels. For an image
    // processor they are no burden, and shrinking them keeps more detail. 1088 lines
    // instead of 1080 cost it half a percent of the width.
    let kept = if matches!(stream, StreamUse::Processed { .. }) { 98 } else { 80 };
    let (mut good, mut rest): (Vec<_>, Vec<_>) = match stream {
        StreamUse::Preview { min_size }
        | StreamUse::Processed { size: min_size }
        | StreamUse::Photo { size: min_size } => {
            // Sensor columns that remain when the image is cut to the wanted shape.
            let visible = |(format, crop): &(MbusFormat, Rect)| {
                let shape = u64::from(format.height) * u64::from(min_size.0) / u64::from(min_size.1.max(1));
                shape.min(format.width.into()) * u64::from(crop.width) / u64::from(format.width.max(1))
            };
            let widest = modes.iter().map(visible).max().unwrap_or(0);
            modes.into_iter().partition(|mode| {
                let covers = mode.0.width >= min_size.0 && mode.0.height >= min_size.1;
                covers && visible(mode) * 100 >= widest * kept
            })
        }
        StreamUse::Still { max_pixels } => {
            let (mut good, rest): (Vec<_>, _) = modes.into_iter().partition(|m| area(m) <= max_pixels.into());
            good.reverse();
            (good, rest)
        }
    };
    if !matches!(stream, StreamUse::Still { .. }) {
        rest.reverse();
    }
    good.append(&mut rest);
    good
}

fn sensor_modes(sensor: &Subdev) -> Result<Vec<(MbusFormat, Rect)>> {
    let mut modes = vec![];
    for code in sensor.bus_codes(0)?.into_iter().filter(|&c| BayerOrder::from_mbus(c).is_some()) {
        for (width, height) in sensor.frame_sizes(0, code)? {
            let mode = sensor.set_format(0, Which::Try, MbusFormat { width, height, code })?;
            // The driver may answer with something else than it listed.
            if mode.code != code || mode.width == 0 || mode.height == 0 {
                continue;
            }
            // Without selection support, assume that the mode shows the whole view.
            let whole = Rect { left: 0, top: 0, width: u32::MAX, height: u32::MAX };
            modes.push((mode, sensor.selection(0, Which::Try, selection::CROP).unwrap_or(whole)));
        }
    }
    Ok(modes)
}

fn open_sensor(graph: &MediaGraph, camera: &Camera) -> Result<Subdev> {
    let devnode = graph.entities.get(&camera.sensor).and_then(|e| e.devnode.as_ref());
    Ok(Subdev::open(devnode.ok_or_else(|| Error::Unsupported("the sensor has no device node".into()))?)?)
}

/// Every raw image size that a sensor offers. It does not disturb a running stream.
pub fn sizes(graph: &MediaGraph, camera: &Camera) -> Result<Vec<(u32, u32)>> {
    let modes = sensor_modes(&open_sensor(graph, camera)?)?;
    Ok(modes.iter().map(|(format, _)| (format.width, format.height)).collect())
}

/// Whether the driver always delivers the whole readout. Then nothing behind it enlarges pictures.
pub fn delivers_whole(graph: &MediaGraph) -> bool {
    graph.bridge.compatible().iter().any(|c| c == "qcom,sm7150-camss")
}

/// Lowest and highest code of a sensor's analogue gain.
pub fn gain_codes(graph: &MediaGraph, camera: &Camera) -> Result<(i32, i32)> {
    let gain = open_sensor(graph, camera)?.control(control::ANALOGUE_GAIN)?;
    Ok((gain.min, gain.max))
}

/// The devices of a configured stream.
struct Active {
    entities: Vec<u32>,
    sensor: Option<Subdev>,
    lens: Option<Subdev>,
    node: Option<VideoNode>,
    pool: Option<BufferPool>,
    isp: Option<Titan170>,
    ipe: Option<Ipe>,
    photo: Option<Photo>,
    /// Raw frames beside the processed ones.
    raws: Option<Raws>,
    phase: Option<Phase>,
    /// The SM7150's driver, which delivers the whole readout.
    whole: bool,
    /// From the start of a frame to the driver's time for it. Raw frames have the time when they
    /// were complete. Processed ones have that of their first line, or in the SM7150's driver
    /// the same as raw ones.
    readout_ns: i64,
    line_ns: f64,
    /// The sensor merges exposures and has a control of its own for them.
    merges: bool,
    /// Newest frame from the sensor that nobody asked for yet, and its start.
    captured: Option<(u32, i64)>,
    /// What the last frame showed.
    windows: Option<Windows>,
}

impl Active {
    /// Frames that take this long are not worth waiting for.
    const SLOW_NS: f64 = 1e8;

    fn slow(&self) -> bool {
        let value = |id| self.sensor.as_ref().and_then(|s| s.control(id).ok()).map_or(0.0, |c| f64::from(c.value));
        value(control::VBLANK) * self.line_ns + self.readout_ns as f64 > Self::SLOW_NS
    }
}

pub struct CamssBackend {
    device: Arc<CamssDevice>,
    active: Option<Active>,
    /// The manufacturer's.
    tuning: Option<Arc<Tree>>,
    /// The processors behind the first one failed, so go on without them.
    ipe_failed: bool,
    /// Buffers for raw frames beside the processed ones, or 0.
    keep_raw: u32,
    recording: bool,
    /// Sizes to choose from for processed pictures.
    readouts: Vec<(u32, u32)>,
    fps: u32,
    /// Capture phase images, too.
    phase: bool,
    /// The sensor merges exposures.
    merge: bool,
}

/// Frames for the image processor to fill, while a second one works on others. That one also makes
/// the photos beside a recording in 4K, and with 5 the first one ran out of frames meanwhile.
const INPUTS: u32 = 7;
/// Photos are large. One is in the works, and the GPU has the others.
const PHOTOS: u32 = 3;

impl CamssBackend {
    pub fn new(device: Arc<CamssDevice>) -> Self {
        Self {
            device,
            active: None,
            tuning: None,
            ipe_failed: false,
            keep_raw: 0,
            recording: false,
            readouts: vec![],
            fps: 30,
            phase: false,
            merge: false,
        }
    }

    /// The caller cleans up through `teardown`, also after an error.
    fn configure(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig> {
        let mut graph = graph.clone();
        let (mut stream, mut program) = (stream, None);
        // This driver delivers the whole readout. Others cut out the shape of the program.
        let whole_readout = delivers_whole(&graph);
        // Slow motion does without the second processor. Samsung has other noise settings for that,
        // which nobody can export yet.
        let ready = self.tuning.is_some() && !self.ipe_failed && self.fps <= 60 && Ipe::exists();
        let output = if let StreamUse::Processed { size } = &mut stream {
            if !whole_readout {
                let modes = sensor_modes(&open_sensor(&graph, camera)?)?.into_iter().map(|m| m.0);
                let columns = modes.filter(|m| titan170::accepts(*m)).map(|m| m.width).max().unwrap_or(0);
                program = Program::covering(*size, columns).filter(|_| ready);
                // The picture is cut and shrunk to the wanted size later.
                *size = program.map_or(*size, |p| p.size);
            }
            Output::Processed
        } else {
            Output::Raw
        };
        let (route, beside, focus) = {
            // Held until the links are set, so that no other stream puts them back meanwhile.
            let mut in_use = self.device.in_use();
            // Another program may have changed links since the graph was read.
            graph.links = self.device.media.topology()?.links;
            let graph = &graph;
            let sensor_busy = in_use.contains(&camera.sensor);
            let Some(route) = route(graph, camera.sensor, output, &in_use).filter(|_| !sensor_busy) else {
                return Err(match self::route(graph, camera.sensor, output, &HashSet::new()) {
                    Some(_) => Error::Busy(format!("a running camera shares hardware with {}", camera.id)),
                    None => Error::Unsupported(format!("no path for {output:?} pictures of {}", camera.id)),
                });
            };
            let pixels = route.iter().rev().nth(1).filter(|_| output == Output::Processed && self.keep_raw > 0);
            let beside = pixels.and_then(|link| raws::links(graph, link));
            let beside = beside.filter(|links| !links.iter().any(|l| in_use.contains(&l.sink.entity)));
            if pixels.is_some() && beside.is_none() {
                eprintln!("{}: no free path for raw frames beside the pictures", camera.id);
            }
            let focus = Some(()).filter(|()| self.phase && output == Output::Processed);
            let focus = focus.and_then(|()| phase::links(graph, &route, &in_use)).unwrap_or_default();
            let all = [&route[..], &focus[..]].concat();
            let sinks = all.iter().chain(beside.iter().flatten()).map(|l| l.sink.entity);
            let entities: Vec<u32> = [camera.sensor].into_iter().chain(sinks).collect();
            in_use.extend(&entities);
            self.active = Some(Active {
                entities,
                sensor: None,
                lens: None,
                node: None,
                pool: None,
                isp: None,
                ipe: None,
                photo: None,
                raws: None,
                phase: None,
                whole: whole_readout,
                readout_ns: 0,
                line_ns: 0.0,
                merges: false,
                captured: None,
                windows: None,
            });
            let steps = conflicts(graph, &all).map(|l| (l, false));
            for (link, enable) in steps.chain(all.iter().filter(|l| !l.enabled()).map(|l| (l, true))) {
                self.device.media.setup_link(link, enable)?;
            }
            (route, beside, focus)
        };
        let graph = &graph;
        let Some(active) = &mut self.active else { unreachable!("set above") };

        let open = |id: u32| -> Result<Subdev> {
            let devnode = graph.entities.get(&id).and_then(|e| e.devnode.as_ref());
            let missing = || Error::Unsupported(format!("entity {id} has no device node"));
            Ok(Subdev::open(devnode.ok_or_else(missing)?)?)
        };
        let sensor = open(camera.sensor)?;
        // Each stage receives on the sink pad of one link and sends on the source of the next.
        let stages = route
            .windows(2)
            .map(|pair| Ok((open(pair[0].sink.entity)?, pair[0].sink, pair[1].source)))
            .collect::<Result<Vec<_>>>()?;
        let mut modes = sensor_modes(&sensor)?;
        let whole = modes.iter().map(|m| m.1).reduce(around);
        if output == Output::Processed {
            modes.retain(|(format, _)| titan170::accepts(*format));
            let chosen = |format: &MbusFormat| self.readouts.contains(&(format.width, format.height));
            if modes.iter().any(|(format, _)| chosen(format)) {
                modes.retain(|(format, _)| chosen(format));
            }
            // Photos want the pixels that the sensor would join.
            if beside.is_some() {
                let widest = modes.iter().map(|(format, _)| format.width).max();
                modes.retain(|(format, _)| Some(format.width) == widest);
            }
        }
        let of_whole = |format: MbusFormat, size| {
            Program::of_whole((format.width, format.height), size).filter(|_| whole_readout && ready)
        };
        // The format of the last stage's output.
        let delivered = |format: MbusFormat| match stream {
            StreamUse::Processed { size } => {
                let without = if whole_readout { (format.width, format.height) } else { size };
                let (width, height) = of_whole(format, size).map_or(without, |p| p.size);
                MbusFormat { width, height, code: YUYV8_1_5X8 }
            }
            _ => format,
        };
        let (format, crop) = rank_modes(modes, stream)
            .into_iter()
            .find(|(format, _)| propagate(&stages, Which::Try, *format, delivered(*format)).is_ok())
            .ok_or_else(|| Error::Unsupported(format!("no mode of {} fits the receiver", camera.id)))?;
        let chosen = sensor.set_format(0, Which::Active, format)?;
        if chosen != format {
            return Err(Error::Unsupported(format!("sensor offered {format} and set {chosen}")));
        }
        if self.fps > 30 && output == Output::Processed {
            speed_up(&sensor, format, self.fps)?;
        }
        let merges = self.merge && output == Output::Processed;
        if merges {
            sensor.set_controls(&[(control::HDR_SENSOR_MODE, 1)], None)?;
        }
        active.merges = merges;
        let last = delivered(format);
        propagate(&stages, Which::Active, format, last)?;

        let hblank = sensor.control(control::HBLANK)?.value;
        let line_ns = (f64::from(format.width) + f64::from(hblank)) * 1e9 / sensor.pixel_rate()?.max(1) as f64;
        let readout_ns = (f64::from(format.height) * line_ns) as i64;
        active.line_ns = line_ns;
        if output == Output::Raw || whole_readout {
            active.readout_ns = readout_ns;
        }

        if !focus.is_empty() {
            // Contrast is enough to focus, and a picture matters more.
            match Phase::open(graph, &focus, format, whole_readout.then_some(readout_ns)) {
                Ok(phase) => active.phase = Some(phase),
                Err(e) => {
                    eprintln!("{}: no phase images: {e}", camera.id);
                    // The receiver starts everything that is linked.
                    self.device.media.setup_link(&focus[0], false)?;
                }
            }
        }

        let missing = |what: &str| Error::Unsupported(format!("{what} node is missing"));
        let node = route.last().and_then(|l| graph.entities.get(&l.sink.entity)?.devnode.as_ref());
        let node = VideoNode::open(node.ok_or_else(|| missing("video"))?)?;
        let (pixels, bayer) = if let StreamUse::Processed { size } = stream {
            program = program.or(of_whole(format, size));
            let (width, height) = (last.width, last.height);
            // The settings and statistics nodes have the name of the pixel path.
            let pix = route.last().and_then(|l| graph.entities.get(&l.source.entity)?.name.strip_suffix("pix"));
            let open = |what: &str| {
                let name = format!("{}{what}", pix.unwrap_or_default());
                let found = graph.entities.values().find(|e| e.name == name);
                found.and_then(|e| e.devnode.as_deref()).ok_or_else(|| missing(what))
            };
            let view = whole.map_or([0.0, 0.0, 1.0, 1.0], |whole| share(crop, whole));
            let nodes = (open("params")?, open("stats")?);
            let stock = self.tuning.clone().map(|tree| Stock { tree, alone: program.is_none() });
            let readout = (format.width, format.height);
            let picture = program.map_or((width, height), |p| p.output);
            active.isp = Some(Titan170::open(nodes, readout, (width, height), picture, whole_readout, view, stock)?);
            let mut pixels = node.set_format(width, height, NV12)?;
            check_layout(&pixels, (width, height), NV12, width, 3)?;
            if let (Some(program), Some(tree)) = (program, &self.tuning) {
                node.set_layout(PixelFormat { size: program.room(), ..pixels })?;
                let (ipe, processed) =
                    Ipe::open(program, Tree::clone(tree), self.fps).inspect_err(|_| self.ipe_failed = true)?;
                active.ipe = Some(ipe);
                pixels = processed;
            }
            (pixels, None)
        } else {
            let Some(bayer) = BayerOrder::from_mbus(format.code) else { unreachable!("sensor_modes filters") };
            let pixels = node.set_format(format.width, format.height, bayer.packed())?;
            let line = format.width.div_ceil(4) * 5;
            check_layout(&pixels, (format.width, format.height), bayer.packed(), line, 2)?;
            if matches!(stream, StreamUse::Photo { .. }) {
                let ready = self.tuning.clone().filter(|_| !self.ipe_failed);
                let tree = ready.ok_or_else(|| Error::Unsupported("no tuning or no processor for photos".into()))?;
                let (photo, pixels) = Photo::open(tree, pixels, bayer).inspect_err(|_| self.ipe_failed = true)?;
                active.photo = Some(photo);
                (pixels, None)
            } else {
                (pixels, Some(bayer))
            }
        };

        // A missing or broken focus motor makes a fixed-focus camera, not an error.
        let lens = camera.lens.and_then(|id| open(id).ok()).filter(|l| l.control(control::FOCUS_ABSOLUTE).is_ok());
        // The mode stays until somebody sets another one, so do it for every stream.
        if let Some(lens) = lens.as_ref().filter(|l| l.control(control::OIS_MODE).is_ok()) {
            if let Err(e) = lens.set_controls(&[(control::OIS_MODE, self.recording.into())], None) {
                eprintln!("{}: the lens keeps its way to steady the picture: {e}", camera.id);
            }
        }
        // Sensors start at their fastest rate, 120 frames per second on the IMX355.
        let vblank = sensor.control(control::VBLANK)?;
        let slowed = (FRAME_NS / line_ns) as i32 - format.height as i32;
        sensor.set_controls(&[(control::VBLANK, slowed.clamp(vblank.min, vblank.max))], None)?;
        if let Some(links) = &beside {
            // Pictures without photos beside them are worth more than none.
            // Also those that seemed enabled: a stream that got killed leaves them so, and they are
            // in conflict with the route above.
            let linked = links.iter().try_for_each(|l| self.device.media.setup_link(l, true));
            // The IMX616 takes two lines of time for each line of a picture then: 31.2 ms measured from the
            // first to the last of 1836, with 8.3 µs a line.
            let readout = if merges { 2 * readout_ns } else { readout_ns };
            let opened =
                linked.map_err(Error::from).and_then(|()| Raws::open(graph, links, format, readout, self.keep_raw));
            match opened {
                Ok(raws) => active.raws = Some(raws),
                Err(e) => {
                    eprintln!("{}: no raw frames beside the pictures: {e}", camera.id);
                    // The CSID starts every output that is linked.
                    self.device.media.setup_link(&links[0], false)?;
                }
            }
        }
        (active.sensor, active.lens, active.node) = (Some(sensor), lens, Some(node));
        let size = (format.width, format.height);
        Ok(StreamConfig { format: pixels, bayer, sensor: Some(SensorMode { size, crop, line_ns }) })
    }

    fn pool(&mut self) -> Result<&mut BufferPool> {
        self.active.as_mut().and_then(|a| a.pool.as_mut()).ok_or_else(not_ready)
    }
}

/// Default frame time, 30 per second.
const FRAME_NS: f64 = 1e9 / 30.0;

fn not_ready() -> Error {
    Error::Unsupported("the stream is not configured or has no buffers".into())
}

const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));
/// `MEDIA_BUS_FMT_YUYV8_1_5X8`, the bus code for NV12 between the pixel path and its node.
const YUYV8_1_5X8: u32 = 0x2004;

/// Choose another link frequency if the sensor does not reach `fps` with the usual one. The
/// driver takes only those that `format` has a mode for.
fn speed_up(sensor: &Subdev, format: MbusFormat, fps: u32) -> Result<()> {
    let reaches = || -> Result<bool> {
        let (blank, least) = (sensor.control(control::HBLANK)?.value, sensor.control(control::VBLANK)?.min);
        let frame = (i64::from(format.width) + i64::from(blank)) * (i64::from(format.height) + i64::from(least));
        Ok(sensor.pixel_rate()? >= frame * i64::from(fps) / 100 * 99)
    };
    if reaches()? {
        return Ok(());
    }
    let menu = sensor.control(control::LINK_FREQ)?;
    for index in menu.min..=menu.max {
        if sensor.set_controls(&[(control::LINK_FREQ, index)], None).is_ok() && reaches()? {
            return Ok(());
        }
    }
    Err(Error::Unsupported(format!("the sensor has no {fps} frames per second in {format}")))
}

/// The smallest rectangle around both.
fn around(a: Rect, b: Rect) -> Rect {
    let side = |a: (i32, u32), b: (i32, u32)| {
        let start = a.0.min(b.0);
        let end = (i64::from(a.0) + i64::from(a.1)).max(i64::from(b.0) + i64::from(b.1));
        (start, (end - i64::from(start)) as u32)
    };
    let (left, width) = side((a.left, a.width), (b.left, b.width));
    let (top, height) = side((a.top, a.height), (b.top, b.height));
    Rect { left, top, width, height }
}

/// Position and size of `part` as fractions of `whole`.
fn share(part: Rect, whole: Rect) -> [f32; 4] {
    let (width, height) = (whole.width.max(1) as f32, whole.height.max(1) as f32);
    let (left, top) = ((part.left - whole.left) as f32, (part.top - whole.top) as f32);
    [left / width, top / height, part.width as f32 / width, part.height as f32 / height]
}

/// Set one format along the chain. Every stage has to pass it on unchanged, and the last
/// one has to deliver `last`.
fn propagate(stages: &[(Subdev, PadId, PadId)], which: Which, format: MbusFormat, last: MbusFormat) -> Result<()> {
    for (i, (stage, sink, source)) in stages.iter().enumerate() {
        let out = if i + 1 == stages.len() { last } else { format };
        for (pad, want) in [(sink.index, format), (source.index, out)] {
            let got = stage.set_format(pad, which, want)?;
            if got != want {
                return Err(Error::Unsupported(format!("entity {} turns {want} into {got}", sink.entity)));
            }
        }
    }
    Ok(())
}

/// `line` is the least number of bytes in a line, and `halves` counts the planes' lines in
/// halves of the picture's height.
pub(crate) fn check_layout(got: &PixelFormat, size: (u32, u32), fourcc: FourCc, line: u32, halves: u32) -> Result<()> {
    let bytes = u64::from(got.stride) * u64::from(size.1) * u64::from(halves) / 2;
    if ((got.width, got.height), got.fourcc) != (size, fourcc) || got.stride < line || bytes > u64::from(got.size) {
        return Err(Error::Unsupported(format!("video node answered {size:?} {fourcc} with {got:?}")));
    }
    Ok(())
}

impl PipelineBackend for CamssBackend {
    fn match_topology(&self, graph: &MediaGraph, camera: &Camera) -> bool {
        graph.bridge.info.driver == "qcom-camss" && route(graph, camera.sensor, Output::Raw, &HashSet::new()).is_some()
    }

    fn configure_streams(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig> {
        self.teardown()?;
        self.configure(graph, camera, stream).inspect_err(|_| {
            // The first error is the useful one.
            let _ = self.teardown();
        })
    }

    fn allocate_dmabufs(&mut self, count: u32) -> Result<&[DmaBuf]> {
        let active = self.active.as_mut().ok_or_else(not_ready)?;
        let node = active.node.take().ok_or_else(not_ready)?;
        if let Some(photo) = &mut active.photo {
            let pool = active.pool.insert(node.into_pool(count)?);
            photo.allocate(pool.buffers(), PHOTOS).inspect_err(|_| self.ipe_failed = true)?;
            return Ok(photo.outputs());
        }
        let Some(ipe) = &mut active.ipe else { return Ok(active.pool.insert(node.into_pool(count)?).buffers()) };
        let pool = active.pool.insert(node.into_pool(INPUTS)?);
        ipe.allocate(pool.buffers(), count).inspect_err(|_| self.ipe_failed = true)?;
        Ok(ipe.outputs())
    }

    fn set_controls(&mut self, controls: &FrameControls) -> Result<FrameControls> {
        let active = self.active.as_mut().ok_or_else(not_ready)?;
        let sensor = active.sensor.as_ref().ok_or_else(not_ready)?;
        let mut taken = *controls;
        let set = |device: &Subdev, controls: &mut [(u32, &mut Option<i32>)]| -> Result<()> {
            let given: Vec<_> = controls.iter().filter_map(|(id, value)| Some((*id, (**value)?))).collect();
            let got = device.set_controls(&given, None)?;
            for (value, got) in controls.iter_mut().filter_map(|(_, v)| v.as_mut()).zip(got) {
                *value = got;
            }
            Ok(())
        };
        // The frame length limits the exposure, so they cannot share a call. The longer
        // frame has to come first, and the shorter one last. Otherwise the driver cuts the
        // old exposure to the new frame, and one picture can show that.
        let shorter = match controls.vblank {
            Some(vblank) => vblank < sensor.control(control::VBLANK)?.value,
            None => false,
        };
        if active.merges {
            // Every frame has the same length and the numbers for all exposures come together.
            controls.merge.map_or(Ok(()), |values| sensor.set_array(control::IMX616_HDR, &values))?;
        } else if !shorter {
            set(sensor, &mut [(control::VBLANK, &mut taken.vblank)])?;
        }
        if !active.merges {
            set(
                sensor,
                &mut [
                    (control::EXPOSURE, &mut taken.exposure_lines),
                    (control::ANALOGUE_GAIN, &mut taken.analogue_gain),
                    (control::DIGITAL_GAIN, &mut taken.digital_gain),
                ],
            )?;
        }
        if shorter && !active.merges {
            set(sensor, &mut [(control::VBLANK, &mut taken.vblank)])?;
            // An exposure that does not fit into the shorter frame was cut again.
            if let Some(lines) = &mut taken.exposure_lines {
                *lines = sensor.control(control::EXPOSURE)?.value;
            }
        }
        let moved = active.lens.as_ref().map(|lens| set(lens, &mut [(control::FOCUS_ABSOLUTE, &mut taken.focus)]));
        if !matches!(moved, Some(Ok(()))) {
            taken.focus = None;
        }
        if let Some(Err(e)) = moved {
            // A picture without focus is worth more than none. The next stream tries again.
            eprintln!("the focus motor failed, the lens stays where it is: {e}");
            active.lens = None;
        }
        Ok(taken)
    }

    fn queue_request(&mut self, buffer: u32, controls: &FrameControls) -> Result<ControlTiming> {
        self.set_controls(controls)?;
        match &mut self.active {
            Some(Active { photo: Some(photo), .. }) => photo.give(buffer).inspect_err(|_| self.ipe_failed = true)?,
            Some(Active { ipe: Some(ipe), .. }) => ipe.give(buffer).inspect_err(|_| self.ipe_failed = true)?,
            _ => self.pool()?.queue(buffer, None)?,
        }
        // CAMSS has no Request API.
        Ok(ControlTiming::Delayed)
    }

    fn sensor_state(&self) -> Result<SensorState> {
        let active = self.active.as_ref().ok_or_else(not_ready)?;
        let sensor = active.sensor.as_ref().ok_or_else(not_ready)?;
        Ok(SensorState {
            exposure_lines: sensor.control(control::EXPOSURE)?,
            analogue_gain: sensor.control(control::ANALOGUE_GAIN)?,
            digital_gain: sensor.control(control::DIGITAL_GAIN).ok(),
            vblank: sensor.control(control::VBLANK)?,
            focus: active.lens.as_ref().and_then(|l| l.control(control::FOCUS_ABSOLUTE).ok()),
        })
    }

    fn start(&mut self) -> Result<()> {
        // The driver refuses settings and statistics once pictures flow.
        if let Some(isp) = self.active.as_mut().and_then(|a| a.isp.as_mut()) {
            isp.start()?;
        }
        let active = self.active.as_mut().ok_or_else(not_ready)?;
        let pool = active.pool.as_mut().ok_or_else(not_ready)?;
        if active.ipe.is_some() || active.photo.is_some() {
            (0..pool.buffers().len() as u32).try_for_each(|index| pool.queue(index, None))?;
        }
        // The pixel path of the SM7150 has to be the first one.
        if active.whole {
            pool.start()?;
        }
        // In this order. The driver of the Galaxy A52 refuses phase images after raw frames.
        active.phase.as_mut().map_or(Ok(()), Phase::start)?;
        active.raws.as_mut().map_or(Ok(()), Raws::start)?;
        if !active.whole {
            pool.start()?;
        }
        Ok(())
    }

    fn poll_fds(&self) -> Vec<BorrowedFd<'_>> {
        let active = self.active.iter();
        active
            .flat_map(|a| {
                let pool = a.pool.iter().map(|p| p.as_fd());
                pool.chain(a.ipe.iter().flat_map(Ipe::poll_fds))
                    .chain(a.photo.iter().flat_map(Photo::poll_fds))
                    .chain(a.raws.iter().map(Raws::fd))
                    .chain(a.phase.iter().map(Phase::poll_fd))
            })
            .collect()
    }

    fn handle_frame_done(&mut self) -> Result<Option<Frame>> {
        let active = self.active.as_mut().ok_or_else(not_ready)?;
        let pool = active.pool.as_ref().ok_or_else(not_ready)?;
        active.phase.as_mut().map_or(Ok(()), Phase::advance)?;
        if let Some(photo) = &mut active.photo {
            while let Some(mut frame) = pool.dequeue()? {
                frame.timestamp_ns -= active.readout_ns;
                active.captured = Some((frame.sequence, frame.timestamp_ns));
                photo.take(frame).map_or(Ok(()), |unused| pool.queue(unused.index, None))?;
            }
            let (raw, done) = photo.advance().inspect_err(|_| self.ipe_failed = true)?;
            raw.map_or(Ok(()), |raw| pool.queue(raw.index, None))?;
            return Ok(done);
        }
        let (Some(ipe), Some(isp)) = (&mut active.ipe, &mut active.isp) else {
            let mut frame = pool.dequeue()?;
            if let Some(frame) = &mut frame {
                frame.timestamp_ns -= active.readout_ns;
                active.captured = Some((frame.sequence, frame.timestamp_ns));
                active.raws.iter_mut().for_each(|raws| raws.saw(frame));
                active.phase.iter_mut().for_each(|phase| phase.saw(frame));
            }
            return Ok(frame);
        };
        while let Some(mut frame) = pool.dequeue()? {
            frame.timestamp_ns -= active.readout_ns;
            active.captured = Some((frame.sequence, frame.timestamp_ns));
            active.raws.iter_mut().for_each(|raws| raws.saw(&frame));
            active.phase.iter_mut().for_each(|phase| phase.saw(&frame));
            // Every frame has settings, unless something is wrong with it.
            let Some((windows, shot)) = isp.update_of(frame.sequence)?.filter(|_| !frame.corrupt) else {
                pool.queue(frame.index, None)?;
                continue;
            };
            let cut = active.windows.replace(windows) != Some(windows);
            ipe.take(frame, shot, cut);
        }
        let Some(done) = ipe.advance().inspect_err(|_| self.ipe_failed = true)? else { return Ok(None) };
        pool.queue(done.input, None)?;
        Ok(Some(done.frame))
    }

    fn teardown(&mut self) -> Result<()> {
        let Some(mut active) = self.active.take() else { return Ok(()) };
        // They still read the pool's buffers.
        (active.ipe, active.photo) = (None, None);
        // Stopping the pixel path of the SM7150 resets the other ones, so they come first. With
        // long exposures they would wait for more frames, and after the reset there are none.
        if active.whole && !active.slow() {
            (active.raws, active.phase) = (None, None);
        }
        let stopped = active.pool.as_mut().map_or(Ok(()), |p| p.stop().map_err(Error::from));
        let stopped = stopped.and(active.isp.as_mut().map_or(Ok(()), Titan170::stop));
        let stopped = stopped.and(active.phase.as_mut().map_or(Ok(()), Phase::stop));
        // Links cannot change while a node or subdevice still streams.
        (active.isp, active.raws, active.phase) = (None, None, None);
        (active.pool, active.node, active.lens, active.sensor) = (None, None, None, None);
        let released = self.device.release(&active.entities);
        stopped.and(released)
    }
}

impl CamssBackend {
    fn isp(&mut self) -> Result<&mut Titan170> {
        self.active.as_mut().and_then(|a| a.isp.as_mut()).ok_or_else(not_ready)
    }

    fn photo(&mut self) -> Option<&mut Photo> {
        self.active.as_mut()?.photo.as_mut()
    }
}

impl HardwareIspBackend for CamssBackend {
    fn keep_raw(&mut self, buffers: u32) {
        self.keep_raw = buffers;
    }

    fn record(&mut self, recording: bool) {
        self.recording = recording;
    }

    fn raw_frames(&self) -> Option<(PixelFormat, BayerOrder, &[DmaBuf])> {
        Some(self.active.as_ref()?.raws.as_ref()?.frames())
    }

    fn take_raw(&mut self) -> Result<Option<Frame>> {
        self.active.as_mut().and_then(|a| a.raws.as_mut()).map_or(Ok(None), Raws::take)
    }

    fn give_raw(&mut self, buffer: u32) -> Result<()> {
        self.active.as_ref().and_then(|a| a.raws.as_ref()).ok_or_else(not_ready)?.give(buffer)
    }

    fn set_tuning(&mut self, data: &[u8]) -> Result<()> {
        self.tuning = Some(Arc::new(Tree::parse(data)?));
        Ok(())
    }

    fn captured(&mut self) -> Option<(u32, i64)> {
        self.active.as_mut()?.captured.take()
    }

    fn set_isp(&mut self, settings: &IspSettings) -> Result<()> {
        let Some(Active { photo: Some(photo), pool, .. }) = &mut self.active else {
            return self.isp()?.apply(settings);
        };
        let unused = photo.apply(settings).inspect_err(|_| self.ipe_failed = true)?;
        Ok(unused.zip(pool.as_ref()).map_or(Ok(()), |(frame, pool)| pool.queue(frame.index, None))?)
    }

    fn shading_mesh(&self, lux: f32, temperature_k: f32) -> Option<ShadingMesh> {
        self.active.as_ref()?.isp.as_ref()?.shading_mesh(lux, temperature_k)
    }

    fn locate(&mut self, sequence: u32, part: Rect) -> Result<Rect> {
        // A photo shows the whole readout.
        self.photo().map(|_| Ok(part)).unwrap_or_else(|| self.isp()?.locate(sequence, part))
    }

    fn shown(&mut self, sequence: u32) -> Result<Rect> {
        self.isp()?.shown(sequence)
    }

    fn take_statistics(&mut self) -> Result<Option<FrameStats>> {
        match self.photo() {
            Some(photo) => Ok(photo.take_statistics()),
            None => self.isp()?.take_statistics(),
        }
    }

    fn take_raw_statistics(&mut self) -> Option<RawStatistics> {
        self.active.as_mut()?.isp.as_mut()?.take_raw_statistics()
    }

    fn set_readouts(&mut self, sizes: Vec<(u32, u32)>, fps: u32, phase: bool, merge: bool) {
        (self.readouts, self.fps, self.phase, self.merge) = (sizes, fps, phase, merge);
    }

    fn take_phase(&mut self, sequence: u32) -> Result<Option<PhaseFrame>> {
        self.active.as_mut().and_then(|a| a.phase.as_mut()).map_or(Ok(None), |p| p.take(sequence))
    }

    fn has_phase(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.phase.is_some())
    }
}

impl Drop for CamssBackend {
    fn drop(&mut self) {
        // Nobody is left to tell, and the kernel stops the stream on close.
        let _ = self.teardown();
    }
}
