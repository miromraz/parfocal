//! `parfocal-ctl capture-raw`

use crate::{dng, read_tuning, Args, Result};
use parfocal_discovery::{BackendKind, Camera, MediaGraph, Profiles, ResolvedCamera, Roots};
use parfocal_pipeline::{
    CaptureBackend, CaptureDevice, FrameControls, PipelineBackend, SensorState, StreamConfig, StreamUse,
};
use parfocal_v4l2::{DmaBuf, Frame, MediaDevice, RawFormat};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    os::fd::AsRawFd,
    path::PathBuf,
};

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub frames: u32,
    pub skip: u32,
    pub out: PathBuf,
    pub full: bool,
    pub controls: FrameControls,
}

impl Default for Options {
    fn default() -> Self {
        Self { frames: 1, skip: 0, out: ".".into(), full: false, controls: FrameControls::default() }
    }
}

pub struct Found {
    path: PathBuf,
    backend: BackendKind,
    graph: MediaGraph,
    camera: Camera,
    pub resolved: ResolvedCamera,
}

pub fn find(args: &Args) -> Result<Found> {
    let wanted = args.device.as_ref().and_then(|d| d.to_str()).ok_or("--device is not valid text")?;
    let roots = Roots::default();
    let profiles = Profiles::load(&args.data)?;
    let board = roots.board_compatible()?;
    for path in roots.nodes("media")? {
        let graph = match MediaDevice::open(&path).map_err(Into::into).and_then(|m| MediaGraph::read(&roots, &path, &m))
        {
            Ok(graph) => graph,
            Err(e) => {
                eprintln!("parfocal-ctl: {}: {e}", path.display());
                continue;
            }
        };
        for camera in graph.cameras() {
            let resolved = profiles.resolve(&board, &graph, &camera);
            if camera.id != wanted && !resolved.label.as_ref().is_some_and(|l| l.eq_ignore_ascii_case(wanted)) {
                continue;
            }
            return match profiles.backend(&graph, &camera) {
                Some(backend @ (BackendKind::QcomCamssRdi | BackendKind::GenericRaw)) => {
                    Ok(Found { path, backend, graph, camera, resolved })
                }
                other => Err(format!("{}: no raw capture for backend {other:?}", camera.id).into()),
            };
        }
    }
    Err(format!("no camera named {wanted:?}, see `parfocal-ctl list`").into())
}

pub fn open(found: &Found, stream: StreamUse, count: u32) -> Result<(CaptureBackend, StreamConfig, Vec<DmaBuf>)> {
    let device = CaptureDevice::open(&found.path)?;
    let mut backend = if found.backend == BackendKind::GenericRaw {
        CaptureBackend::generic(device)
    } else {
        CaptureBackend::new(device)
    };
    let config = backend.configure_streams(&found.graph, &found.camera, stream)?;
    let buffers = backend.allocate_dmabufs(count)?.iter().map(DmaBuf::try_clone);
    let buffers = buffers.collect::<std::result::Result<_, _>>()?;
    Ok((backend, config, buffers))
}

/// Returns false when frames were lost or damaged.
pub fn run(out: &mut impl Write, args: &Args) -> Result<bool> {
    let options = &args.capture;
    let found = find(args)?;
    let Found { graph, camera, resolved, .. } = &found;
    let generic = found.backend == BackendKind::GenericRaw;
    let tuning = read_tuning(out, resolved, generic)?;
    if generic {
        if let Some(position) = options.controls.focus {
            let lens = resolved
                .tuning
                .as_ref()
                .filter(|t| t.tier == parfocal_discovery::Tier::Board)
                .and_then(|_| tuning.as_ref()?.lens);
            if !lens.is_some_and(|l| (l.min..=l.max).contains(&position)) {
                return Err("focus requires a position inside this module's calibrated range".into());
            }
        }
    }
    fs::create_dir_all(&options.out)?;

    let stream = if options.full {
        StreamUse::Still { max_pixels: u32::MAX }
    } else {
        StreamUse::Preview { min_size: (1280, 720) }
    };
    let (mut backend, config, buffers) = open(&found, stream, if options.full { 3 } else { 6 })?;
    let layout = RawFormat::from_fourcc(config.format.fourcc).ok_or("not a raw stream")?;
    let sensor = &graph.entities[&camera.sensor].name;
    writeln!(out, "{sensor}: {config:?}")?;

    for index in 0..buffers.len() {
        let controls = if index == 0 { options.controls } else { FrameControls::default() };
        backend.queue_request(index as u32, &controls)?;
    }
    let state = backend.optional_state()?;
    if state.is_none() {
        writeln!(out, "sensor controls unavailable, omitting exposure metadata")?;
    }
    let expected = if let (Some(mode), Some(state)) = (config.sensor, state) {
        let exposure_us = mode.line_ns * f64::from(state.exposure_lines.value) / 1000.0;
        writeln!(
            out,
            "exposure {} lines ({exposure_us:.0} us), gain {}, digital gain {:?}, vblank {}, focus {:?}",
            state.exposure_lines.value,
            state.analogue_gain.value,
            state.digital_gain.map(|c| c.value),
            state.vblank.value,
            state.focus.map(|c| c.value)
        )?;
        Some(mode.line_ns * f64::from(config.format.height as i32 + state.vblank.value))
    } else {
        None
    };

    backend.start()?;
    let (mut previous, mut first, mut dropped, mut damaged, mut late) = (None::<Frame>, None::<Frame>, 0u64, 0, 0);
    let (mut count, total) = (0, options.skip + options.frames);
    while count < total {
        let frame = wait(&mut backend)?;
        let gap = previous.map_or(0, |p| frame.sequence.wrapping_sub(p.sequence).wrapping_sub(1));
        let interval = previous.map_or(0.0, |p| (frame.timestamp_ns - p.timestamp_ns) as f64 / 1e6);
        let short = frame.bytes_used < config.format.stride * config.format.height;
        let bad = frame.corrupt || short;
        if short {
            // The rest of the buffer belongs to an older frame.
            writeln!(out, "frame {}: only {} bytes, not saved, DAMAGED", frame.sequence, frame.bytes_used)?;
        } else if count >= options.skip {
            // SAFETY: the frame is complete, and the mapping ends before the buffer is queued again.
            let data = unsafe { buffers[frame.index as usize].map() }?;
            let raw = dng::Raw {
                data: &data[..frame.bytes_used as usize],
                width: config.format.width,
                height: config.format.height,
                stride: config.format.stride,
                layout,
                black: tuning.as_ref().and_then(|t| {
                    let white = (1u32 << layout.packing.bits()) - 1;
                    let scale = (1u32 << t.bit_depth) - 1;
                    let size = (config.format.width, config.format.height);
                    let black = match state {
                        Some(s) => t.black_at(size, t.gain.gain(s.analogue_gain.value))?,
                        None => t.black_level?.map(f32::from),
                    };
                    Some(black.map(|b| (b * white as f32 / scale as f32).round() as u16))
                }),
                model: sensor,
            };
            save(args, &raw, &frame, camera, &config, state.as_ref())?;
            writeln!(
                out,
                "frame {} at {:.3} ms (+{interval:.3} ms), {} bytes, mean {:?}{}{}",
                frame.sequence,
                frame.timestamp_ns as f64 / 1e6,
                frame.bytes_used,
                means(&raw).map(f64::round),
                if gap > 0 { format!(", {gap} lost before it") } else { String::new() },
                if bad { ", DAMAGED" } else { "" }
            )?;
        }
        dropped += u64::from(gap);
        // Without a free buffer CAMSS does not count the frame, so only the time shows it.
        late += u32::from(gap == 0 && expected.is_some_and(|ns| interval * 1e6 > 1.5 * ns));
        damaged += u32::from(bad);
        first = first.or(Some(frame));
        previous = Some(frame);
        count += 1;
        if count < total {
            backend.queue_request(frame.index, &FrameControls::default())?;
        }
    }
    backend.teardown()?;
    if let (Some(first), Some(last)) = (first, previous) {
        let steps = f64::from(last.sequence.wrapping_sub(first.sequence).max(1));
        let measured = (last.timestamp_ns - first.timestamp_ns) as f64 / 1e6 / steps;
        let expectation = expected.map_or(String::new(), |ns| format!(" ({:.3} expected)", ns / 1e6));
        writeln!(
            out,
            "{total} frames, {dropped} lost, {late} late, {damaged} damaged, {measured:.3} ms per frame{expectation}"
        )?;
    }
    Ok(dropped == 0 && damaged == 0)
}

pub fn wait(backend: &mut CaptureBackend) -> Result<Frame> {
    loop {
        if let Some(frame) = backend.handle_frame_done()? {
            return Ok(frame);
        }
        let fd = backend.poll_fds().first().ok_or("no stream")?.as_raw_fd();
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one initialised pollfd that outlives the call.
        match unsafe { libc::poll(&mut poll, 1, 5000) } {
            0 => return Err("no frame for 5 seconds".into()),
            n if n < 0 => return Err(std::io::Error::last_os_error().into()),
            _ => {}
        }
    }
}

/// Per position in the 2x2 pattern, from every 16th pair of lines.
pub fn means(raw: &dng::Raw) -> [f64; 4] {
    let (mut sums, mut counts) = ([0u64; 4], [0u64; 4]);
    for pair in raw.data.chunks_exact(raw.stride as usize * 2).take(raw.height as usize / 2).step_by(16) {
        for (row, line) in pair.chunks_exact(raw.stride as usize).enumerate() {
            for x in 0..raw.width as usize {
                let i = row * 2 + x % 2;
                sums[i] += u64::from(raw.layout.packing.sample(line, x));
                counts[i] += 1;
            }
        }
    }
    std::array::from_fn(|i| sums[i] as f64 / counts[i].max(1) as f64)
}

fn save(
    args: &Args,
    raw: &dng::Raw,
    frame: &Frame,
    camera: &Camera,
    config: &StreamConfig,
    state: Option<&SensorState>,
) -> Result<()> {
    let base = args.capture.out.join(format!("frame-{:04}", frame.sequence));
    fs::write(base.with_extension("bin"), &raw.data[..raw.stride as usize * raw.height as usize])?;
    let bayer = raw.layout.bayer.map_or_else(|| "mono".to_string(), |b| format!("{b:?}"));
    let mut facts = format!(
        "camera = {:?}\nsensor = {:?}\nwidth = {}\nheight = {}\nstride = {}\nfourcc = \"{}\"\nbayer = \"{bayer}\"\n\
         bit_depth = {}\nsequence = {}\ntimestamp_ns = {}\n",
        camera.id,
        raw.model,
        raw.width,
        raw.height,
        raw.stride,
        config.format.fourcc,
        raw.layout.packing.bits(),
        frame.sequence,
        frame.timestamp_ns
    );
    if let Some(mode) = config.sensor {
        let crop = mode.crop;
        facts += &format!(
            "crop = [{}, {}, {}, {}]\nline_ns = {:.3}\n",
            crop.left, crop.top, crop.width, crop.height, mode.line_ns
        );
    }
    if let Some(state) = state {
        facts += &format!(
            "exposure_lines = {}\nanalogue_gain = {}\nvblank = {}\n",
            state.exposure_lines.value, state.analogue_gain.value, state.vblank.value
        );
        for (name, control) in [("digital_gain", state.digital_gain), ("focus", state.focus)] {
            if let Some(c) = control {
                facts += &format!("{name} = {}\n", c.value);
            }
        }
    }
    if let Some(black) = raw.black {
        facts += &format!("black_level = {black:?}\n");
    }
    fs::write(base.with_extension("toml"), facts)?;
    let mut file = BufWriter::new(File::create(base.with_extension("dng"))?);
    dng::write(&mut file, raw)?;
    Ok(file.flush()?)
}
