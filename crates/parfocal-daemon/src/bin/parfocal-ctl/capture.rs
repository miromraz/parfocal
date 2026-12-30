//! `parfocal-ctl capture-raw`

use crate::{dng, Args, Result};
use parfocal_3a::Tuning;
use parfocal_discovery::{BackendKind, Camera, MediaGraph, Profiles, ResolvedCamera, Roots};
use parfocal_pipeline::{
    camss::{CamssBackend, CamssDevice},
    FrameControls, PipelineBackend, SensorState, StreamConfig, StreamUse,
};
use parfocal_v4l2::{DmaBuf, Frame, MediaDevice};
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
    graph: MediaGraph,
    camera: Camera,
    resolved: ResolvedCamera,
}

/// Find the camera that `--device` names by its id or by its label in any letter case.
pub fn find(args: &Args) -> Result<Found> {
    let wanted = args.device.as_ref().and_then(|d| d.to_str()).ok_or("--device is not valid text")?;
    let roots = Roots::default();
    let profiles = Profiles::load(&args.data)?;
    let board = roots.board_compatible()?;
    for path in roots.nodes("media")? {
        let graph = match MediaDevice::open(&path).map_err(Into::into).and_then(|m| MediaGraph::read(&roots, &path, &m))
        {
            Ok(graph) => graph,
            // The camera may be on another device.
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
            return match profiles.bridge(&graph.bridge).map(|rule| rule.backend) {
                Some(BackendKind::QcomCamssRdi) => Ok(Found { path, graph, camera, resolved }),
                other => Err(format!("{}: no raw capture for backend {other:?}", camera.id).into()),
            };
        }
    }
    Err(format!("no camera named {wanted:?}, see `parfocal-ctl list`").into())
}

/// Configure a camera and get its buffers. The caller queues them and starts it.
pub fn open(found: &Found, stream: StreamUse, count: u32) -> Result<(CamssBackend, StreamConfig, Vec<DmaBuf>)> {
    let mut backend = CamssBackend::new(CamssDevice::open(&found.path)?);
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
    let tuning = match &resolved.tuning {
        Some(file) => Some(Tuning::parse(&fs::read_to_string(&file.path)?)?),
        None => None,
    };
    fs::create_dir_all(&options.out)?;

    let stream = if options.full {
        StreamUse::Still { max_pixels: u32::MAX }
    } else {
        StreamUse::Preview { min_size: (1280, 720) }
    };
    let (mut backend, config, buffers) = open(&found, stream, if options.full { 3 } else { 6 })?;
    let (Some(bayer), Some(mode)) = (config.bayer, config.sensor) else { return Err("not a raw stream".into()) };
    let sensor = &graph.entities[&camera.sensor].name;
    writeln!(out, "{sensor}: {config:?}")?;

    for index in 0..buffers.len() {
        let controls = if index == 0 { options.controls } else { FrameControls::default() };
        backend.queue_request(index as u32, &controls)?;
    }
    let state = backend.sensor_state()?;
    let expected = mode.line_ns * f64::from(config.format.height as i32 + state.vblank.value);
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

    backend.start()?;
    let (mut previous, mut first, mut dropped, mut damaged, mut late) = (None::<Frame>, None::<Frame>, 0, 0, 0);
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
                data: &data,
                width: config.format.width,
                height: config.format.height,
                stride: config.format.stride,
                bayer,
                black: tuning
                    .as_ref()
                    .map(|t| t.black_level.map(|b| (u32::from(b) * 1023 / ((1 << t.bit_depth) - 1)) as u16)),
                model: sensor,
            };
            save(args, &raw, &frame, camera, &config, &state)?;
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
        dropped += gap;
        // Without a free buffer CAMSS does not count the frame, so only the time shows it.
        late += u32::from(gap == 0 && interval * 1e6 > 1.5 * expected);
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
        writeln!(
            out,
            "{total} frames, {dropped} lost, {late} late, {damaged} damaged, {measured:.3} ms per frame ({:.3} expected)",
            expected / 1e6
        )?;
    }
    Ok(dropped == 0 && damaged == 0)
}

pub fn wait(backend: &mut CamssBackend) -> Result<Frame> {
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

/// Mean of each position in the 2x2 pattern, from every 16th pair of lines.
pub fn means(raw: &dng::Raw) -> [f64; 4] {
    let (mut sums, mut lines) = ([0u64; 4], 0u64);
    for pair in raw.data.chunks_exact(raw.stride as usize * 2).step_by(16) {
        for (row, line) in pair.chunks_exact(raw.stride as usize).enumerate() {
            for group in line[..raw.width as usize / 4 * 5].chunks_exact(5) {
                sums[row * 2] += u64::from(group[0]) + u64::from(group[2]);
                sums[row * 2 + 1] += u64::from(group[1]) + u64::from(group[3]);
            }
        }
        lines += 1;
    }
    sums.map(|s| s as f64 * 4.0 / (lines * u64::from(raw.width / 4 * 2)).max(1) as f64)
}

fn save(
    args: &Args,
    raw: &dng::Raw,
    frame: &Frame,
    camera: &Camera,
    config: &StreamConfig,
    state: &SensorState,
) -> Result<()> {
    let base = args.capture.out.join(format!("frame-{:04}", frame.sequence));
    fs::write(base.with_extension("bin"), &raw.data[..raw.stride as usize * raw.height as usize])?;
    let mode = config.sensor.as_ref().ok_or("no sensor mode")?;
    let crop = mode.crop;
    let mut facts = format!(
        "camera = {:?}\nsensor = {:?}\nwidth = {}\nheight = {}\nstride = {}\nfourcc = \"{}\"\nbayer = \"{:?}\"\n\
         bit_depth = 10\ncrop = [{}, {}, {}, {}]\nsequence = {}\ntimestamp_ns = {}\n\
         line_ns = {:.3}\nexposure_lines = {}\nanalogue_gain = {}\nvblank = {}\n",
        camera.id,
        raw.model,
        raw.width,
        raw.height,
        raw.stride,
        config.format.fourcc,
        raw.bayer,
        crop.left,
        crop.top,
        crop.width,
        crop.height,
        frame.sequence,
        frame.timestamp_ns,
        mode.line_ns,
        state.exposure_lines.value,
        state.analogue_gain.value,
        state.vblank.value,
    );
    for (name, control) in [("digital_gain", state.digital_gain), ("focus", state.focus)] {
        if let Some(c) = control {
            facts += &format!("{name} = {}\n", c.value);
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
