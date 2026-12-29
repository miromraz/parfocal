//! Raw capture on Qualcomm CAMSS: sensor, optional bridge, CSIPHY, CSID, VFE raw dump
//! interface (RDI), video node. The pixel path and its statistics stay unused.

use crate::{
    ControlTiming, Error, FrameControls, PipelineBackend, Result, SensorMode, SensorState, StreamConfig, StreamUse,
};
use opencam_discovery::{Camera, MediaGraph};
use opencam_v4l2::{
    control, function, selection, BayerOrder, BufferPool, DmaBuf, Frame, Link, MbusFormat, MediaDevice, PadId,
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

/// Links from a sensor to a video node, avoiding the entities in `busy`.
pub fn route(graph: &MediaGraph, sensor: u32, busy: &HashSet<u32>) -> Option<Vec<Link>> {
    walk(graph, sensor, busy, 8)
}

fn walk(graph: &MediaGraph, entity: u32, busy: &HashSet<u32>, depth: u32) -> Option<Vec<Link>> {
    let depth = depth.checked_sub(1)?;
    let csid = graph.entities.get(&entity)?.name.strip_prefix("msm_csid");
    graph.outgoing(entity).find_map(|link| {
        let sink = graph.entities.get(&link.sink.entity)?;
        // Source pad 1 of CSID n carries virtual channel 0 to the first RDI of VFE n.
        let wrong_output = csid.is_some_and(|n| link.source.index != 1 || sink.name != format!("msm_vfe{n}_rdi0"));
        if busy.contains(&sink.id) || wrong_output {
            return None;
        }
        let rest = if sink.function == function::VIDEO_IO { vec![] } else { walk(graph, sink.id, busy, depth)? };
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
    let (mut good, mut rest): (Vec<_>, Vec<_>) = match stream {
        // A preview may lose a fifth of the width. The binned mode of the S5KGW1P reads
        // 4000 of 4624 columns, and its full view has eight times as many pixels.
        StreamUse::Preview { min_size } => {
            // Sensor columns that remain when the image is cut to the wanted shape.
            let visible = |(format, crop): &(MbusFormat, Rect)| {
                let shape = u64::from(format.height) * u64::from(min_size.0) / u64::from(min_size.1.max(1));
                shape.min(format.width.into()) * u64::from(crop.width) / u64::from(format.width.max(1))
            };
            let widest = modes.iter().map(visible).max().unwrap_or(0);
            modes.into_iter().partition(|mode| {
                let covers = mode.0.width >= min_size.0 && mode.0.height >= min_size.1;
                covers && visible(mode) * 5 >= widest * 4
            })
        }
        StreamUse::Still { max_pixels } => {
            let (mut good, rest): (Vec<_>, _) = modes.into_iter().partition(|m| area(m) <= max_pixels.into());
            good.reverse();
            (good, rest)
        }
    };
    if matches!(stream, StreamUse::Preview { .. }) {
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
}

pub struct CamssBackend {
    device: Arc<CamssDevice>,
    active: Option<Active>,
}

impl CamssBackend {
    pub fn new(device: Arc<CamssDevice>) -> Self {
        Self { device, active: None }
    }

    /// The caller cleans up through `teardown`, also after an error.
    fn configure(&mut self, graph: &MediaGraph, camera: &Camera, stream: StreamUse) -> Result<StreamConfig> {
        let mut graph = graph.clone();
        let route = {
            // Held until the links are set, so that no other stream puts them back meanwhile.
            let mut in_use = self.device.in_use();
            // Another program may have changed links since the graph was read.
            graph.links = self.device.media.topology()?.links;
            let graph = &graph;
            let sensor_busy = in_use.contains(&camera.sensor);
            let Some(route) = route(graph, camera.sensor, &in_use).filter(|_| !sensor_busy) else {
                return Err(match self::route(graph, camera.sensor, &HashSet::new()) {
                    Some(_) => Error::Busy(format!("a running camera shares hardware with {}", camera.id)),
                    None => Error::Unsupported(format!("no raw capture path for {}", camera.id)),
                });
            };
            let entities: Vec<u32> = [camera.sensor].into_iter().chain(route.iter().map(|l| l.sink.entity)).collect();
            in_use.extend(&entities);
            self.active = Some(Active { entities, sensor: None, lens: None, node: None, pool: None });
            let steps = conflicts(graph, &route).map(|l| (l, false));
            for (link, enable) in steps.chain(route.iter().filter(|l| !l.enabled()).map(|l| (l, true))) {
                self.device.media.setup_link(link, enable)?;
            }
            route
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
        let (format, crop) = rank_modes(sensor_modes(&sensor)?, stream)
            .into_iter()
            .find(|(format, _)| propagate(&stages, Which::Try, *format).is_ok())
            .ok_or_else(|| Error::Unsupported(format!("no raw mode of {} fits the receiver", camera.id)))?;
        let chosen = sensor.set_format(0, Which::Active, format)?;
        if chosen != format {
            return Err(Error::Unsupported(format!("sensor offered {format} and set {chosen}")));
        }
        propagate(&stages, Which::Active, format)?;

        let node = route.last().and_then(|l| graph.entities.get(&l.sink.entity)?.devnode.as_ref());
        let node = VideoNode::open(node.ok_or_else(|| Error::Unsupported("video node is missing".into()))?)?;
        let Some(bayer) = BayerOrder::from_mbus(format.code) else { unreachable!("sensor_modes filters") };
        let pixels = node.set_format(format.width, format.height, bayer.packed())?;
        check_layout(&pixels, format, bayer)?;

        // A missing or broken focus motor makes a fixed-focus camera, not an error.
        let lens = camera.lens.and_then(|id| open(id).ok()).filter(|l| l.control(control::FOCUS_ABSOLUTE).is_ok());
        let hblank = sensor.control(control::HBLANK)?.value;
        let line_ns = (f64::from(format.width) + f64::from(hblank)) * 1e9 / sensor.pixel_rate()?.max(1) as f64;
        // Sensors start at their fastest rate, 120 frames per second on the IMX355.
        let vblank = sensor.control(control::VBLANK)?;
        let slowed = (FRAME_NS / line_ns) as i32 - format.height as i32;
        sensor.set_controls(&[(control::VBLANK, slowed.clamp(vblank.min, vblank.max))], None)?;
        (active.sensor, active.lens, active.node) = (Some(sensor), lens, Some(node));
        Ok(StreamConfig { format: pixels, bayer: Some(bayer), sensor: Some(SensorMode { crop, line_ns }) })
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

/// Set one format along the chain. Every stage has to pass it on unchanged.
fn propagate(stages: &[(Subdev, PadId, PadId)], which: Which, format: MbusFormat) -> Result<()> {
    for (stage, sink, source) in stages {
        for got in [stage.set_format(sink.index, which, format)?, stage.set_format(source.index, which, format)?] {
            if got != format {
                return Err(Error::Unsupported(format!("entity {} turns {format} into {got}", sink.entity)));
            }
        }
    }
    Ok(())
}

fn check_layout(got: &PixelFormat, want: MbusFormat, bayer: BayerOrder) -> Result<()> {
    let line = want.width.div_ceil(4) * 5;
    let fits = got.stride >= line && u64::from(got.stride) * u64::from(want.height) <= u64::from(got.size);
    if (got.width, got.height, got.fourcc) != (want.width, want.height, bayer.packed()) || !fits {
        return Err(Error::Unsupported(format!("video node answered {want} with {got:?}")));
    }
    Ok(())
}

impl PipelineBackend for CamssBackend {
    fn match_topology(&self, graph: &MediaGraph, camera: &Camera) -> bool {
        graph.bridge.info.driver == "qcom-camss" && route(graph, camera.sensor, &HashSet::new()).is_some()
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
        Ok(active.pool.insert(node.into_pool(count)?).buffers())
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
        if !shorter {
            set(sensor, &mut [(control::VBLANK, &mut taken.vblank)])?;
        }
        set(
            sensor,
            &mut [
                (control::EXPOSURE, &mut taken.exposure_lines),
                (control::ANALOGUE_GAIN, &mut taken.analogue_gain),
                (control::DIGITAL_GAIN, &mut taken.digital_gain),
            ],
        )?;
        if shorter {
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
        self.pool()?.queue(buffer, None)?;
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
        Ok(self.pool()?.start()?)
    }

    fn poll_fd(&self) -> Option<BorrowedFd<'_>> {
        Some(self.active.as_ref()?.pool.as_ref()?.as_fd())
    }

    fn handle_frame_done(&mut self) -> Result<Option<Frame>> {
        Ok(self.pool()?.dequeue()?)
    }

    fn teardown(&mut self) -> Result<()> {
        let Some(mut active) = self.active.take() else { return Ok(()) };
        let stopped = active.pool.as_mut().map_or(Ok(()), |p| p.stop().map_err(Error::from));
        // Links cannot change while a node or subdevice still streams.
        (active.pool, active.node, active.lens, active.sensor) = (None, None, None, None);
        let released = self.device.release(&active.entities);
        stopped.and(released)
    }
}

impl Drop for CamssBackend {
    fn drop(&mut self) {
        // Nobody is left to tell, and the kernel stops the stream on close.
        let _ = self.teardown();
    }
}
