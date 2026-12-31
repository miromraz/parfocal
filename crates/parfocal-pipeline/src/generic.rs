//! Single-stream receivers with transparent subdevices and raw capture to one memory plane.

use crate::{
    camss::{around, check_layout, modes_on, open, open_sensor, propagate, rank_modes, share, stages},
    Error, Result, SensorMode, StreamConfig, StreamUse,
};
use parfocal_discovery::{Camera, MediaGraph};
use parfocal_v4l2::{control, FourCc, Link, MbusFormat, RawFormat, Rect, Subdev, VideoNode, Which};

fn video(graph: &MediaGraph, route: &[Link]) -> Result<VideoNode> {
    let path = route.last().and_then(|l| graph.entities[&l.sink.entity].devnode.as_ref());
    Ok(VideoNode::open(path.ok_or_else(|| Error::Unsupported("missing video node".into()))?)?)
}

fn modes(
    sensor: &Subdev,
    pad: u16,
    formats: &[FourCc],
    preview: Option<(u32, u32)>,
) -> Result<Vec<(MbusFormat, Rect)>> {
    let mut modes = modes_on(sensor, pad, preview, |c| RawFormat::for_bus(c).any(|raw| formats.contains(&raw.fourcc)))?;
    modes.dedup();
    Ok(modes)
}

/// Probe without changing any active links or formats.
pub fn sizes(graph: &MediaGraph, camera: &Camera) -> Result<Vec<(u32, u32)>> {
    let sensor = open_sensor(graph, camera)?;
    let mut sizes = vec![];
    let mut error = None;
    for route in graph.raw_routes(camera.sensor, &Default::default()) {
        let found = video(graph, &route).and_then(|node| modes(&sensor, route[0].source.index, &node.formats()?, None));
        match found {
            Ok(modes) => sizes.extend(modes.into_iter().map(|(f, _)| (f.width, f.height))),
            Err(e) => error = Some(e),
        }
    }
    sizes.sort_unstable();
    sizes.dedup();
    if sizes.is_empty() {
        return Err(error.unwrap_or_else(|| Error::Unsupported("no common sensor and capture format".into())));
    }
    Ok(sizes)
}

pub(crate) fn negotiate(
    graph: &MediaGraph,
    route: &[Link],
    fixed: &[Link],
    stream: StreamUse,
    enable: impl FnOnce() -> Result<()>,
) -> Result<(Subdev, VideoNode, StreamConfig)> {
    let pad = route[0].source;
    let sensor = open(graph, pad.entity)?;
    let node = video(graph, route)?;
    let formats = node.formats()?;
    let preview = match stream {
        StreamUse::Preview { min_size } => Some(min_size),
        _ => None,
    };
    let modes = modes(&sensor, pad.index, &formats, preview)?;
    let mut error = Error::Unsupported(format!("no raw mode through {}", node.card));
    let Some(whole) = modes.iter().map(|m| m.1).reduce(around) else { return Err(error) };
    enable()?;
    let stages = stages(graph, route)?;
    for (mode, crop) in rank_modes(modes, stream) {
        if let Err(e) = propagate(&stages, Which::Try, mode, mode) {
            error = e;
            continue;
        }
        let chosen = sensor.set_format(pad.index, Which::Active, mode)?;
        if chosen != mode {
            error = Error::Unsupported(format!("sensor offered {mode} and set {chosen}"));
            continue;
        }
        propagate(&stages, Which::Active, mode, mode)?;
        for link in fixed {
            let sink = link.sink;
            let got = open(graph, sink.entity)?.set_format(sink.index, Which::Active, mode)?;
            if got != mode {
                return Err(Error::Unsupported(format!("fixed sink {} turns {mode} into {got}", sink.entity)));
            }
        }
        let size = (mode.width, mode.height);
        for raw in RawFormat::for_bus(mode.code).filter(|r| formats.contains(&r.fourcc)) {
            let pixels = match node.set_format(mode.width, mode.height, raw.fourcc) {
                Ok(f) => f,
                Err(e) if e.errno() == Some(libc::EINVAL) => {
                    error = e.into();
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if let Err(e) = check_layout(&pixels, size, raw.fourcc, raw.packing.line_bytes(mode.width), 2) {
                error = e;
                continue;
            }
            let timing = sensor.pixel_rate().ok().filter(|&rate| rate > 0).zip(sensor.control(control::HBLANK).ok());
            let timing = timing.map(|(rate, blank)| {
                let line_ns = (f64::from(mode.width) + f64::from(blank.value)) * 1e9 / rate as f64;
                let crop = if crop.width == u32::MAX {
                    Rect { left: 0, top: 0, width: mode.width, height: mode.height }
                } else {
                    crop
                };
                SensorMode { size, crop, line_ns }
            });
            return Ok((
                sensor,
                node,
                StreamConfig { format: pixels, bayer: raw.bayer, view: share(crop, whole, size), sensor: timing },
            ));
        }
    }
    Err(error)
}
