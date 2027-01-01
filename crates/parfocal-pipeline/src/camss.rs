//! Common capture lifecycle and Qualcomm CAMSS setup (RDI and PIX).

use crate::{
    generic,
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

/// Shared by every camera on the device. Reserved against other programs, including libcamera.
#[derive(Debug)]
pub struct CaptureDevice {
    media: MediaDevice,
    changed: Mutex<Vec<Link>>,
    in_use: Mutex<HashSet<u32>>,
}

impl CaptureDevice {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        let media = MediaDevice::open(path)?;
        media.lock().map_err(|e| match e.errno() {
            Some(libc::EAGAIN | libc::EACCES) => Error::Busy(format!("another program uses {}", path.display())),
            _ => e.into(),
        })?;
        Ok(Arc::new(Self { media, changed: Mutex::default(), in_use: Mutex::default() }))
    }

    fn setup_link(&self, link: &Link, enable: bool) -> Result<()> {
        self.media.setup_link(link, enable)?;
        let mut changed = self.changed.lock().unwrap();
        if link.enabled() != enable && !changed.iter().any(|l| (l.source, l.sink) == (link.source, link.sink)) {
            changed.push(*link);
        }
        Ok(())
    }

    fn enable(&self, graph: &MediaGraph, route: &[Link]) -> Result<()> {
        let steps = conflicts(graph, route).map(|l| (l, false));
        for (link, enable) in steps.chain(route.iter().filter(|l| !l.enabled()).map(|l| (l, true))) {
            self.setup_link(link, enable)?;
        }
        Ok(())
    }

    /// The last stream puts the links back. An earlier one could break a camera that still runs.
    fn release(&self, entities: &[u32]) -> Result<()> {
        let mut in_use = self.in_use();
        in_use.retain(|entity| !entities.contains(entity));
        if !in_use.is_empty() {
            return Ok(());
        }
        self.restore(None)
    }

    fn restore(&self, before_attempt: Option<&[Link]>) -> Result<()> {
        // A52 Photo starts Depth independently while Main runs.
        let mut ours = self.changed.lock().unwrap();
        if ours.is_empty() {
            return Ok(());
        }
        let now = self.media.topology()?.links;
        let original = ours.iter().map(|old| {
            before_attempt
                .and_then(|links| links.iter().find(|l| (l.source, l.sink) == (old.source, old.sink)))
                .unwrap_or(old)
        });
        let changed = |enable| {
            let now = &now;
            original.clone().filter(move |old| {
                let same = now.iter().find(|l| (l.source, l.sink) == (old.source, old.sink));
                old.enabled() == enable && same.is_some_and(|l| l.enabled() != enable)
            })
        };
        for (link, enable) in changed(false).map(|l| (l, false)).chain(changed(true).map(|l| (l, true))) {
            self.media.setup_link(link, enable)?;
        }
        if before_attempt.is_none() {
            ours.clear();
        }
        Ok(())
    }

    fn in_use(&self) -> MutexGuard<'_, HashSet<u32>> {
        self.in_use.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Raw,
    Processed,
}

pub fn route(graph: &MediaGraph, sensor: u32, output: Output, busy: &HashSet<u32>) -> Option<Vec<Link>> {
    if graph.entities.get(&sensor)?.function != function::SENSOR {
        return None;
    }
    walk(graph, sensor, output, busy, 8)
}

fn walk(graph: &MediaGraph, entity: u32, output: Output, busy: &HashSet<u32>, depth: u32) -> Option<Vec<Link>> {
    let depth = depth.checked_sub(1)?;
    if busy.contains(&entity) || graph.entities.get(&entity)?.devnode.is_none() {
        return None;
    }
    // CSID has one source pad per VFE line. Pad 4 can also feed a fourth RDI on a lite VFE.
    if graph.entities[&entity].function == function::FORMATTER
        && graph.pads.iter().any(|p| p.id.entity == entity && p.is_source && p.id.index > 1)
    {
        let pad = if output == Output::Raw { 1 } else { 4 };
        let links = line(graph, entity, pad)?;
        return links.iter().all(|l| !busy.contains(&l.sink.entity)).then(|| links.to_vec());
    }
    graph.outgoing(entity).find_map(|link| {
        let sink = graph.entities.get(&link.sink.entity)?;
        if !matches!(sink.function, function::MUX | function::BRIDGE | function::FORMATTER) {
            return None;
        }
        let rest = walk(graph, sink.id, output, busy, depth)?;
        Some([vec![*link], rest].concat())
    })
}

pub(crate) fn line(graph: &MediaGraph, csid: u32, pad: u16) -> Option<[Link; 2]> {
    let lines: Vec<_> = graph
        .outgoing(csid)
        .filter(|l| {
            let vfe = &graph.entities[&l.sink.entity];
            l.source.index == pad
                && l.sink.index == 0
                && vfe.function == function::FORMATTER
                && graph.pads.iter().any(|p| p.id.entity == vfe.id && p.id.index > 1) == (pad == 4)
        })
        .collect();
    let mut input = *lines.first()?;
    // The SM7125 graph links every CSID to every VFE, but only equal indices work.
    if lines.len() > 1 && lines.iter().any(|l| graph.entities[&l.sink.entity].name.contains("vfe")) {
        if let Some((_, n)) = graph.entities[&csid].name.rsplit_once("csid") {
            let prefix = format!("vfe{n}_");
            input = lines.into_iter().find(|l| graph.entities[&l.sink.entity].name.contains(&prefix))?;
        }
    }
    let vfe = &graph.entities[&input.sink.entity];
    vfe.devnode.as_ref()?;
    let video = graph.outgoing(vfe.id).find(|l| l.source.index == 1 && video_node(graph, l.sink.entity).is_some())?;
    Some([*input, *video])
}

fn video_node(graph: &MediaGraph, id: u32) -> Option<&Path> {
    graph.entities.get(&id).filter(|e| e.function == function::VIDEO_IO)?.devnode.as_deref()
}

fn metadata(graph: &MediaGraph, pix: u32) -> Result<(&Path, &Path)> {
    // The drivers swapped pads 2 and 3. Settings go in, statistics come out.
    let settings = graph
        .links
        .iter()
        .filter(|l| l.sink.entity == pix && l.sink.index > 1)
        .find_map(|l| video_node(graph, l.source.entity));
    let statistics = graph.outgoing(pix).filter(|l| l.source.index > 1).find_map(|l| video_node(graph, l.sink.entity));
    Ok((
        settings.ok_or_else(|| Error::Unsupported("params node is missing".into()))?,
        statistics.ok_or_else(|| Error::Unsupported("stats node is missing".into()))?,
    ))
}

pub fn processor(graph: &MediaGraph, camera: &Camera) -> Result<()> {
    let pix = route(graph, camera.sensor, Output::Processed, &HashSet::new())
        .and_then(|path| path.last().map(|l| l.source.entity))
        .ok_or_else(|| Error::Unsupported("no PIX path with params and stats".into()))?;
    let (params, stats) = metadata(graph, pix)?;
    for (name, node) in [("params", params), ("stats", stats)] {
        if !node.exists() {
            return Err(Error::Unsupported(format!("{name} node is missing")));
        }
    }
    let sensor = graph.entities[&camera.sensor].device.as_ref().and_then(|d| d.of_node.as_ref());
    let is = |name| sensor.is_some_and(|s| s.compatible.iter().any(|c| c == name));
    if is("samsung,s5kgw1p") {
        let lens = camera.lens.and_then(|id| open(graph, id).ok());
        if !lens.is_some_and(|l| l.has_control(control::OIS_MODE)) {
            return Err(Error::Unsupported("missing OIS lens or mode control".into()));
        }
    }
    if is("sony,imx616") {
        let sensor = open_sensor(graph, camera)?;
        if !sensor.has_control(control::HDR_SENSOR_MODE) || !sensor.has_control(control::IMX616_HDR) {
            return Err(Error::Unsupported("missing HDR mode or exposure control".into()));
        }
    }
    Ok(())
}

/// A CSID starts every output that is linked, and most inputs accept only one link.
pub fn conflicts<'a>(graph: &'a MediaGraph, route: &'a [Link]) -> impl Iterator<Item = &'a Link> {
    let on_route = |entity| route.iter().any(|l| l.source.entity == entity || l.sink.entity == entity);
    graph.links.iter().filter(move |l| {
        l.enabled()
            && !l.immutable()
            && (on_route(l.source.entity) || on_route(l.sink.entity))
            && !route.iter().any(|r| (r.source, r.sink) == (l.source, l.sink))
    })
}

pub fn rank_modes(mut modes: Vec<(MbusFormat, Rect)>, stream: StreamUse) -> Vec<(MbusFormat, Rect)> {
    let area = |m: &(MbusFormat, Rect)| u64::from(m.0.width) * u64::from(m.0.height);
    modes.sort_by_key(area);
    // A preview may lose a fifth of the width: the binned mode of the S5KGW1P reads 4000 of 4624
    // columns. For an image processor, 1088 lines instead of 1080 cost half a percent.
    let kept = if matches!(stream, StreamUse::Processed { .. }) { 98 } else { 80 };
    let (mut good, mut rest): (Vec<_>, Vec<_>) = match stream {
        StreamUse::Preview { min_size }
        | StreamUse::Processed { size: min_size }
        | StreamUse::Photo { size: min_size } => {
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
    modes_on(sensor, 0, None, |c| BayerOrder::from_mbus(c).is_some())
}

pub(crate) fn modes_on(
    sensor: &Subdev,
    pad: u16,
    preview: Option<(u32, u32)>,
    accepts: impl Fn(u32) -> bool,
) -> Result<Vec<(MbusFormat, Rect)>> {
    let mut modes = vec![];
    for code in sensor.bus_codes(pad)?.into_iter().filter(|&c| accepts(c)) {
        for (width, height) in sensor.frame_sizes_for(pad, code, preview)? {
            let mode = sensor.set_format(pad, Which::Try, MbusFormat { width, height, code })?;
            if mode.code != code || mode.width == 0 || mode.height == 0 {
                continue;
            }
            // Without selection support, assume that the mode shows the whole view.
            let whole = Rect { left: 0, top: 0, width: u32::MAX, height: u32::MAX };
            modes.push((mode, sensor.selection(pad, Which::Try, selection::CROP).unwrap_or(whole)));
        }
    }
    Ok(modes)
}

pub(crate) fn open_sensor(graph: &MediaGraph, camera: &Camera) -> Result<Subdev> {
    let devnode = graph.entities.get(&camera.sensor).and_then(|e| e.devnode.as_ref());
    Ok(Subdev::open(devnode.ok_or_else(|| Error::Unsupported("the sensor has no device node".into()))?)?)
}

pub fn sizes(graph: &MediaGraph, camera: &Camera) -> Result<Vec<(u32, u32)>> {
    let modes = sensor_modes(&open_sensor(graph, camera)?)?;
    Ok(modes.iter().map(|(format, _)| (format.width, format.height)).collect())
}

/// Whether the driver always delivers the whole readout. Then nothing behind it enlarges pictures.
pub fn delivers_whole(graph: &MediaGraph) -> bool {
    graph.bridge.compatible().iter().any(|c| c == "qcom,sm7150-camss")
}

pub fn gain_codes(graph: &MediaGraph, camera: &Camera) -> Result<(i32, i32)> {
    let gain = open_sensor(graph, camera)?.control(control::ANALOGUE_GAIN)?;
    Ok((gain.min, gain.max))
}

#[derive(Default)]
struct Active {
    entities: Vec<u32>,
    sensor: Option<Subdev>,
    lens: Option<Subdev>,
    node: Option<VideoNode>,
    pool: Option<BufferPool>,
    isp: Option<Titan170>,
    ipe: Option<Ipe>,
    photo: Option<Photo>,
    raws: Option<Raws>,
    phase: Option<Phase>,
    whole: bool,
    /// From the start of a frame to the driver's time for it. The SM7150's driver takes the end of the
    /// frame, others the first line of processed ones.
    readout_ns: i64,
    line_ns: f64,
    merges: bool,
    captured: Option<(u32, i64)>,
    windows: Option<Windows>,
}

impl Active {
    const SLOW_NS: f64 = 1e8;

    fn slow(&self) -> bool {
        let value = |id| self.sensor.as_ref().and_then(|s| s.control(id).ok()).map_or(0.0, |c| f64::from(c.value));
        value(control::VBLANK) * self.line_ns + self.readout_ns as f64 > Self::SLOW_NS
    }
}

pub struct CaptureBackend {
    generic: bool,
    device: Arc<CaptureDevice>,
    active: Option<Active>,
    tuning: Option<Arc<Tree>>,
    ipe_failed: bool,
    keep_raw: u32,
    recording: bool,
    readouts: Vec<(u32, u32)>,
    fps: u32,
    phase: bool,
    merge: bool,
}

/// With 5, the first processor ran out of frames beside photos in a 4K recording.
const INPUTS: u32 = 7;
const PHOTOS: u32 = 3;

impl CaptureBackend {
    pub fn new(device: Arc<CaptureDevice>) -> Self {
        Self {
            generic: false,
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

    pub fn generic(device: Arc<CaptureDevice>) -> Self {
        let mut backend = Self::new(device);
        backend.generic = true;
        backend
    }

    pub fn is_generic(&self) -> bool {
        self.generic
    }

    pub fn optional_state(&self) -> Result<Option<SensorState>> {
        match self.sensor_state() {
            Ok(state) => Ok(Some(state)),
            Err(Error::Kernel(e)) if self.generic && matches!(e.errno(), Some(libc::EINVAL | libc::ENOTTY)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn configure_generic(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig> {
        if !matches!(stream, StreamUse::Preview { .. } | StreamUse::Still { .. }) {
            return Err(Error::Unsupported("generic receivers only deliver raw frames".into()));
        }
        let mut graph = graph.clone();
        let mut busy = self.device.in_use();
        graph.links = self.device.media.topology()?.links;
        let mut error = Error::Unsupported(format!("no raw route for {}", camera.id));
        let routes = graph.raw_routes(camera.sensor, &busy);
        if routes.is_empty() && !graph.raw_routes(camera.sensor, &HashSet::new()).is_empty() {
            return Err(Error::Busy(format!("a running camera shares hardware with {}", camera.id)));
        }
        for route in routes {
            // The kernel also validates fixed links to other consumers of the same pixels.
            let fixed: Vec<_> = graph
                .links
                .iter()
                .copied()
                .filter(|l| {
                    l.immutable()
                        && l.enabled()
                        && graph.entities[&l.sink.entity].function != function::VIDEO_IO
                        && route.iter().any(|r| r.source == l.source && r.sink != l.sink)
                })
                .collect();
            if fixed.iter().any(|l| busy.contains(&l.sink.entity)) {
                error = Error::Busy(format!("a fixed link of {} is in use", camera.id));
                continue;
            }
            let all = [&route[..], &fixed[..]].concat();
            let result = generic::negotiate(&graph, &route, &fixed, stream, || self.device.enable(&graph, &all));
            match result {
                Ok((sensor, node, config)) => {
                    let entities: Vec<_> =
                        [camera.sensor].into_iter().chain(all.iter().map(|l| l.sink.entity)).collect();
                    busy.extend(&entities);
                    let lens = camera
                        .lens
                        .and_then(|id| open(&graph, id).ok())
                        .filter(|l| l.control(control::FOCUS_ABSOLUTE).is_ok());
                    // Unicam timestamps the first byte on UNICAM_FSI despite reporting EOF.
                    let readout_ns = config
                        .sensor
                        .filter(|_| node.driver != "unicam")
                        .map_or(0, |mode| (mode.line_ns * f64::from(mode.size.1)) as i64);
                    self.active = Some(Active {
                        entities,
                        sensor: Some(sensor),
                        lens,
                        node: Some(node),
                        readout_ns,
                        ..Default::default()
                    });
                    return Ok(config);
                }
                Err(e) => {
                    error = e;
                    self.device.restore(Some(&graph.links))?;
                }
            }
        }
        Err(error)
    }

    fn configure(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig> {
        let mut graph = graph.clone();
        let (mut stream, mut program) = (stream, None);
        let whole_readout = delivers_whole(&graph);
        // Samsung has other noise settings for slow motion, which nobody can export yet.
        let ready = self.tuning.is_some() && !self.ipe_failed && self.fps <= 60 && Ipe::exists();
        let output = if let StreamUse::Processed { size } = &mut stream {
            if !whole_readout {
                let modes = sensor_modes(&open_sensor(&graph, camera)?)?.into_iter().map(|m| m.0);
                let columns = modes.filter(|m| titan170::accepts(*m)).map(|m| m.width).max().unwrap_or(0);
                program = Program::covering(*size, columns).filter(|_| ready);
                *size = program.map_or(*size, |p| p.size);
            }
            Output::Processed
        } else {
            Output::Raw
        };
        let (route, beside, focus) = {
            let mut in_use = self.device.in_use();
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
            self.active = Some(Active { entities, whole: whole_readout, ..Default::default() });
            self.device.enable(graph, &all)?;
            (route, beside, focus)
        };
        let graph = &graph;
        let Some(active) = &mut self.active else { unreachable!("set above") };

        let open = |id| open(graph, id);
        let sensor = open(camera.sensor)?;
        let stages = stages(graph, &route)?;
        let mut modes = sensor_modes(&sensor)?;
        let whole = modes.iter().map(|m| m.1).reduce(around);
        if output == Output::Processed {
            modes.retain(|(format, _)| titan170::accepts(*format));
            let chosen = |format: &MbusFormat| self.readouts.contains(&(format.width, format.height));
            if modes.iter().any(|(format, _)| chosen(format)) {
                modes.retain(|(format, _)| chosen(format));
            }
            if beside.is_some() {
                let widest = modes.iter().map(|(format, _)| format.width).max();
                modes.retain(|(format, _)| Some(format.width) == widest);
            }
        }
        let of_whole = |format: MbusFormat, size| {
            Program::of_whole((format.width, format.height), size).filter(|_| whole_readout && ready)
        };
        let delivered = |format: MbusFormat| match stream {
            StreamUse::Processed { size } => {
                // The SM7150's driver copies every picture with the CPU. 240 whole readouts a second are too many.
                let without = if whole_readout && self.fps <= 120 { (format.width, format.height) } else { size };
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
            match Phase::open(graph, &focus, format, whole_readout.then_some(readout_ns)) {
                Ok(phase) => active.phase = Some(phase),
                Err(e) => {
                    eprintln!("{}: no phase images: {e}", camera.id);
                    // The receiver starts everything that is linked.
                    self.device.setup_link(&focus[0], false)?;
                }
            }
        }

        let missing = |what: &str| Error::Unsupported(format!("{what} node is missing"));
        let last_link = route.last().ok_or_else(|| missing("video"))?;
        let node = VideoNode::open(video_node(graph, last_link.sink.entity).ok_or_else(|| missing("video"))?)?;
        let view = whole.map_or([0.0, 0.0, 1.0, 1.0], |whole| share(crop, whole, (format.width, format.height)));
        let (pixels, bayer) = if let StreamUse::Processed { size } = stream {
            program = program.or(of_whole(format, size));
            let (width, height) = (last.width, last.height);
            let nodes = metadata(graph, last_link.source.entity)?;
            let stock = self.tuning.clone().filter(|tree| tree.member("ife").is_some());
            let stock = stock.map(|tree| Stock { tree, alone: program.is_none() });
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
            let linked = links.iter().try_for_each(|l| self.device.setup_link(l, true));
            // The IMX616 takes two lines of time for each line of a picture then: 31.2 ms measured from the
            // first to the last of 1836, with 8.3 µs a line.
            let readout = if merges { 2 * readout_ns } else { readout_ns };
            let opened = linked.and_then(|()| Raws::open(graph, links, format, readout, self.keep_raw));
            match opened {
                Ok(raws) => active.raws = Some(raws),
                Err(e) => {
                    eprintln!("{}: no raw frames beside the pictures: {e}", camera.id);
                    self.device.setup_link(&links[0], false)?;
                }
            }
        }
        (active.sensor, active.lens, active.node) = (Some(sensor), lens, Some(node));
        let size = (format.width, format.height);
        Ok(StreamConfig { format: pixels, bayer, view, sensor: Some(SensorMode { size, crop, line_ns }) })
    }

    fn pool(&mut self) -> Result<&mut BufferPool> {
        self.active.as_mut().and_then(|a| a.pool.as_mut()).ok_or_else(not_ready)
    }
}

const FRAME_NS: f64 = 1e9 / 30.0;

fn not_ready() -> Error {
    Error::Unsupported("the stream is not configured or has no buffers".into())
}

const NV12: FourCc = FourCc(u32::from_le_bytes(*b"NV12"));
/// `MEDIA_BUS_FMT_YUYV8_1_5X8`, the bus code for NV12 between the pixel path and its node.
const YUYV8_1_5X8: u32 = 0x2004;

/// The driver takes only frequencies that `format` has a mode for.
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

pub(crate) fn around(a: Rect, b: Rect) -> Rect {
    let side = |a: (i32, u32), b: (i32, u32)| {
        let start = a.0.min(b.0);
        let end = (i64::from(a.0) + i64::from(a.1)).max(i64::from(b.0) + i64::from(b.1));
        (start, (end - i64::from(start)) as u32)
    };
    let (left, width) = side((a.left, a.width), (b.left, b.width));
    let (top, height) = side((a.top, a.height), (b.top, b.height));
    Rect { left, top, width, height }
}

pub(crate) fn share(part: Rect, whole: Rect, size: (u32, u32)) -> [f32; 4] {
    if whole.width == u32::MAX || part.width == u32::MAX {
        return [0., 0., 1., 1.];
    }
    let (width, height) = (whole.width.max(1) as f32, whole.height.max(1) as f32);
    let (left, top) = ((part.left - whole.left) as f32, (part.top - whole.top) as f32);
    // IMX363 reports the whole array even for centred wide readouts.
    let rows = (part.width as f32 * size.1 as f32 / size.0 as f32).min(part.height as f32);
    let offset = (part.height as f32 - rows) / 2.;
    [left / width, (top + offset) / height, part.width as f32 / width, rows / height]
}

pub(crate) fn open(graph: &MediaGraph, id: u32) -> Result<Subdev> {
    let devnode = graph.entities.get(&id).and_then(|e| e.devnode.as_ref());
    let missing = || Error::Unsupported(format!("entity {id} has no device node"));
    Ok(Subdev::open(devnode.ok_or_else(missing)?)?)
}

pub(crate) fn stages(graph: &MediaGraph, route: &[Link]) -> Result<Vec<(Subdev, PadId, PadId)>> {
    route.windows(2).map(|pair| Ok((open(graph, pair[0].sink.entity)?, pair[0].sink, pair[1].source))).collect()
}

/// Every stage has to pass the format on unchanged, and the last one has to deliver `last`.
pub(crate) fn propagate(
    stages: &[(Subdev, PadId, PadId)],
    which: Which,
    format: MbusFormat,
    last: MbusFormat,
) -> Result<()> {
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

pub(crate) fn check_layout(got: &PixelFormat, size: (u32, u32), fourcc: FourCc, line: u32, halves: u32) -> Result<()> {
    let bytes = u64::from(got.stride) * u64::from(size.1) * u64::from(halves) / 2;
    if ((got.width, got.height), got.fourcc) != (size, fourcc) || got.stride < line || bytes > u64::from(got.size) {
        return Err(Error::Unsupported(format!("video node answered {size:?} {fourcc} with {got:?}")));
    }
    Ok(())
}

impl PipelineBackend for CaptureBackend {
    fn match_topology(&self, graph: &MediaGraph, camera: &Camera) -> bool {
        if self.generic {
            return !graph.raw_routes(camera.sensor, &HashSet::new()).is_empty();
        }
        graph.bridge.info.driver == "qcom-camss" && route(graph, camera.sensor, Output::Raw, &HashSet::new()).is_some()
    }

    fn configure_streams(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig> {
        self.teardown()?;
        if self.generic {
            return self.configure_generic(graph, camera, stream);
        }
        self.configure(graph, camera, stream).inspect_err(|_| {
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
        let outputs = (0..count).map(|_| DmaBuf::allocate(ipe.size())).collect::<parfocal_v4l2::Result<_>>()?;
        let pool = active.pool.insert(node.into_pool(INPUTS)?);
        ipe.allocate(pool.buffers(), outputs).inspect_err(|_| self.ipe_failed = true)?;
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
        // The frame length limits the exposure, so they cannot share a call. The longer frame has to come
        // first and the shorter one last, or the driver cuts the old exposure to the new frame.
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
            if let Some(lines) = &mut taken.exposure_lines {
                *lines = sensor.control(control::EXPOSURE)?.value;
            }
        }
        let moved = active.lens.as_ref().map(|lens| set(lens, &mut [(control::FOCUS_ABSOLUTE, &mut taken.focus)]));
        if !matches!(moved, Some(Ok(()))) {
            taken.focus = None;
        }
        if let Some(Err(e)) = moved {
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
        // Subdevice controls were written immediately.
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
        // The driver of the Galaxy A52 refuses phase images after raw frames.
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
            let Some(mut frame) = pool.dequeue()? else { return Ok(None) };
            let first_line = frame.timestamp_ns - active.readout_ns;
            active.captured = Some((frame.sequence, first_line));
            if !self.generic {
                frame.timestamp_ns = first_line;
            }
            active.raws.iter_mut().for_each(|raws| raws.saw(&frame));
            active.phase.iter_mut().for_each(|phase| phase.saw(&frame));
            return Ok(Some(frame));
        };
        while let Some(mut frame) = pool.dequeue()? {
            frame.timestamp_ns -= active.readout_ns;
            active.captured = Some((frame.sequence, frame.timestamp_ns));
            active.raws.iter_mut().for_each(|raws| raws.saw(&frame));
            active.phase.iter_mut().for_each(|phase| phase.saw(&frame));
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
        (active.ipe, active.photo) = (None, None);
        // Stopping the pixel path of the SM7150 resets the other ones, so they come first.
        if active.whole && !active.slow() {
            (active.raws, active.phase) = (None, None);
        }
        let stopped = active.pool.as_mut().map_or(Ok(()), |p| p.stop().map_err(Error::from));
        let stopped = stopped.and(active.isp.as_mut().map_or(Ok(()), Titan170::stop));
        let stopped = stopped.and(active.phase.as_mut().map_or(Ok(()), Phase::stop));
        (active.isp, active.raws, active.phase) = (None, None, None);
        (active.pool, active.node, active.lens, active.sensor) = (None, None, None, None);
        let released = self.device.release(&active.entities);
        stopped.and(released)
    }
}

impl CaptureBackend {
    fn isp(&mut self) -> Result<&mut Titan170> {
        self.active.as_mut().and_then(|a| a.isp.as_mut()).ok_or_else(not_ready)
    }

    fn photo(&mut self) -> Option<&mut Photo> {
        self.active.as_mut()?.photo.as_mut()
    }
}

impl HardwareIspBackend for CaptureBackend {
    fn keep_raw(&mut self, buffers: u32) {
        self.keep_raw = buffers;
    }

    fn record(&mut self, recording: bool) {
        self.recording = recording;
    }

    fn write_into(&mut self, buffers: &[DmaBuf]) -> Result<bool> {
        let active = self.active.as_mut().ok_or_else(not_ready)?;
        let Some(ipe) = active.ipe.as_mut().filter(|ipe| buffers.iter().all(|b| b.size() >= ipe.size())) else {
            return Ok(false);
        };
        let outputs = buffers.iter().map(DmaBuf::try_clone).collect::<parfocal_v4l2::Result<_>>()?;
        let pool = active.pool.insert(active.node.take().ok_or_else(not_ready)?.into_pool(INPUTS)?);
        ipe.allocate(pool.buffers(), outputs).inspect_err(|_| self.ipe_failed = true)?;
        Ok(true)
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
        self.photo().map(|_| Ok(part)).unwrap_or_else(|| self.isp()?.locate(sequence, part))
    }

    fn shown(&mut self, sequence: u32) -> Result<Rect> {
        match self.photo() {
            Some(photo) => Ok(photo.whole()),
            None => self.isp()?.shown(sequence),
        }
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

impl Drop for CaptureBackend {
    fn drop(&mut self) {
        let _ = self.teardown();
    }
}

#[test]
fn shading_uses_the_centre_of_a_wide_readout() {
    let full = Rect { left: 0, top: 0, width: 4032, height: 3024 };
    let actual = Rect { top: 376, height: 2272, ..full };
    assert_eq!(share(full, full, (4032, 3024)), [0., 0., 1., 1.]);
    let wide = share(actual, full, (4032, 2272));
    assert_eq!(wide, [0., 376. / 3024., 1., 2272. / 3024.]);
    assert_eq!(share(full, full, (2016, 1136)), wide);
    assert_eq!(share(full, full, (4032, 2272)), wide);
}

#[cfg(test)]
#[path = "../../parfocal-discovery/tests/phone/mod.rs"]
mod phone;

#[test]
fn the_links_distinguish_the_video_queues() {
    for name in ["a52q", "sunfish"] {
        let mut graph = phone::Phone::load(&format!("renamed-{name}"), name).graph;
        let sensor = graph.cameras()[0].sensor;
        let busy = HashSet::new();
        let raw = route(&graph, sensor, Output::Raw, &busy).unwrap();
        let pix = route(&graph, sensor, Output::Processed, &busy).unwrap();
        let by_name =
            |suffix: &str| graph.entities.values().find(|e| e.name.ends_with(suffix)).unwrap().devnode.clone().unwrap();
        let (params, stats) = (by_name("vfe0_params"), by_name("vfe0_stats"));
        let phase = by_name("vfe0_video1");
        let beside = by_name(if delivers_whole(&graph) { "vfe0_video0" } else { "vfe0_video2" });
        for entity in graph.entities.values_mut() {
            entity.name.clear();
        }
        assert_eq!(route(&graph, sensor, Output::Raw, &busy).unwrap(), raw);
        assert_eq!(route(&graph, sensor, Output::Processed, &busy).unwrap(), pix);
        let pixels = pix.iter().rev().nth(1).unwrap();
        assert_eq!(metadata(&graph, pixels.sink.entity).unwrap(), (params.as_path(), stats.as_path()));
        let node = |link: Link| video_node(&graph, link.sink.entity).unwrap();
        assert_eq!(node(phase::links(&graph, &pix, &busy).unwrap()[1]), phase);
        assert_eq!(node(raws::links(&graph, pixels).unwrap()[1]), beside);
    }
}
