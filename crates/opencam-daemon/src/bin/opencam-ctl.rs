//! Diagnostic tool: shows what opencam sees on this machine. It changes nothing.

use opencam_discovery::{Entity, MediaGraph, Profiles, Roots};
use opencam_v4l2::{control, function, MediaDevice, Subdev, VideoNode, Which};
use std::{
    collections::HashSet,
    error::Error,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "\
usage: opencam-ctl [--data DIR] list
       opencam-ctl dump-graph [--device /dev/mediaN] [--raw]

list         show each camera with its matched backend, profile and tuning
dump-graph   show every entity, link and active format
  --raw      print the kernel's topology in the form the unit tests read
--data DIR   profile directory (default /usr/share/opencam)
";

struct Args {
    command: String,
    data: PathBuf,
    device: Option<PathBuf>,
    raw: bool,
}

fn parse_args(args: impl Iterator<Item = String>) -> std::result::Result<Args, String> {
    let mut args = args.peekable();
    let mut parsed = Args { command: String::new(), data: "/usr/share/opencam".into(), device: None, raw: false };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--data" => parsed.data = value()?.into(),
            "--device" => parsed.device = Some(value()?.into()),
            "--raw" => parsed.raw = true,
            "list" | "dump-graph" if parsed.command.is_empty() => parsed.command = arg,
            _ => return Err(format!("unexpected argument {arg}")),
        }
    }
    let graph_only = parsed.raw || parsed.device.is_some();
    match parsed.command.as_str() {
        "" => Err("no command given".into()),
        "list" if graph_only => Err("--device and --raw belong to dump-graph".into()),
        _ => Ok(parsed),
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(reason) => {
            eprintln!("opencam-ctl: {reason}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let out = &mut io::stdout().lock();
    let done = if args.command == "list" { list(out, &args) } else { dump_graph(out, &args) };
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        // `opencam-ctl list | head` is not a failure.
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) => {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("opencam-ctl: {e}");
            ExitCode::FAILURE
        }
    }
}

fn joined(list: &[String]) -> String {
    if list.is_empty() {
        "none".into()
    } else {
        list.join(", ")
    }
}

/// Returns false when a device could not be read.
fn list(out: &mut impl Write, args: &Args) -> Result<bool> {
    let roots = Roots::default();
    let profiles = Profiles::load(&args.data)?;
    let board = roots.board_compatible()?;
    writeln!(out, "board: {}", joined(&board))?;
    let platform = profiles.platform(&board);
    if let Some(p) = platform {
        writeln!(out, "platform: {}", p.name)?;
        writeln!(out, "flash LED: {}", p.flash_led.as_deref().unwrap_or("not configured"))?;
    }

    let mut complete = true;
    let mut in_graph = HashSet::new();
    for path in roots.nodes("media")? {
        let graph = match MediaDevice::open(&path)
            .map_err(Into::into)
            .and_then(|media| MediaGraph::read(&roots, &path, &media))
        {
            Ok(graph) => graph,
            Err(e) => {
                eprintln!("opencam-ctl: {}: {e}", path.display());
                complete = false;
                continue;
            }
        };
        in_graph.extend(graph.entities.values().filter_map(|e| e.devnode.clone()));
        let cameras = graph.cameras();
        let rule = profiles.bridge(&graph.bridge);
        if cameras.is_empty() && rule.is_none() {
            continue; // A codec or another device without cameras.
        }
        writeln!(out, "\n{} {} ({})", path.display(), graph.bridge.info.driver, graph.bridge.info.model)?;
        writeln!(out, "  compatible: {}", joined(graph.bridge.compatible()))?;
        match rule {
            Some(r) => writeln!(out, "  backend: {:?}, family {}, software ISP {:?}", r.backend, r.family, r.softisp)?,
            None => writeln!(out, "  backend: none, no profile matches this device")?,
        }
        for camera in cameras {
            let resolved = profiles.resolve(&board, &graph, &camera);
            let sensor = &graph.entities[&camera.sensor];
            writeln!(out, "\n  {}", resolved.label.as_deref().unwrap_or(&sensor.name))?;
            writeln!(out, "    id: {}", camera.id)?;
            let of_node = sensor.device.as_ref().and_then(|d| d.of_node.as_ref());
            let compatible = of_node.map_or(&[][..], |n| &n.compatible);
            writeln!(out, "    sensor: {} [{}]", sensor.name, joined(compatible))?;
            match resolved.facing {
                Some(facing) => writeln!(out, "    facing: {facing:?}")?,
                None => writeln!(out, "    facing: unknown")?,
            }
            match resolved.rotation {
                Some(degrees) => writeln!(out, "    rotation: {degrees}")?,
                None => writeln!(out, "    rotation: unknown")?,
            }
            if let Some(phy) = camera.csiphy {
                writeln!(out, "    csiphy: {phy}")?;
            }
            let part = |id: Option<u32>| id.map_or("none", |id| graph.entities[&id].name.as_str());
            writeln!(out, "    lens: {}", part(camera.lens))?;
            match resolved.tuning {
                Some(t) => writeln!(out, "    tuning: {} (matched by {})", t.path.display(), t.tier)?,
                None => writeln!(out, "    tuning: built-in generic Bayer")?,
            }
        }
    }

    // Drivers such as v4l2loopback have a video node and no media device. Nodes with a
    // device tree entry are codecs and scalers, and opening one can power it up.
    let mut header = false;
    for path in roots.nodes("video")?.into_iter().filter(|p| !in_graph.contains(p)) {
        if roots.device_at(&path)?.of_node.is_some() {
            continue;
        }
        let node = match VideoNode::open(&path) {
            Ok(node) => node,
            Err(e) if e.errno() == Some(libc::ENODEV) => continue, // Not a capture node.
            Err(e) => {
                eprintln!("opencam-ctl: {e}");
                complete = false;
                continue;
            }
        };
        if !header {
            writeln!(out, "\ncapture nodes without a media device")?;
            header = true;
        }
        writeln!(out, "  {} {} ({}, {})", path.display(), node.driver, node.card, node.bus_info)?;
    }
    Ok(complete)
}

/// Returns false when a device could not be read.
fn dump_graph(out: &mut impl Write, args: &Args) -> Result<bool> {
    let roots = Roots::default();
    let paths = match &args.device {
        Some(path) => vec![path.clone()],
        None => roots.nodes("media")?,
    };
    if paths.is_empty() {
        return Err("no /dev/media* devices".into());
    }
    let mut complete = true;
    for path in paths {
        if let Err(e) = dump_device(out, &roots, &path, args.raw) {
            if e.downcast_ref::<io::Error>().is_some() {
                return Err(e); // Writing the output failed.
            }
            eprintln!("opencam-ctl: {}: {e}", path.display());
            complete = false;
        }
    }
    Ok(complete)
}

fn dump_device(out: &mut impl Write, roots: &Roots, path: &Path, raw: bool) -> Result<()> {
    let media = MediaDevice::open(path)?;
    let info = media.info()?;
    if raw {
        writeln!(out, "# {} {} ({})", info.driver, info.model, info.bus_info)?;
        write!(out, "{}", media.raw_topology()?)?;
        return Ok(());
    }
    let graph = MediaGraph::read(roots, path, &media)?;
    let v = info.media_version;
    writeln!(out, "{}", path.display())?;
    writeln!(out, "  driver: {} ({})", info.driver, info.model)?;
    writeln!(out, "  bus: {}", info.bus_info)?;
    writeln!(out, "  media API: {}.{}.{}", v >> 16, (v >> 8) & 0xff, v & 0xff)?;
    writeln!(out, "  compatible: {}", joined(graph.bridge.compatible()))?;
    for entity in graph.entities.values() {
        dump_entity(out, &graph, entity)?;
    }
    writeln!(out)?;
    Ok(())
}

fn dump_entity(out: &mut impl Write, graph: &MediaGraph, entity: &Entity) -> Result<()> {
    let kind = match entity.function {
        function::SENSOR => "sensor".into(),
        function::LENS => "lens".into(),
        function::FLASH => "flash".into(),
        function::VIDEO_IO => "video node".into(),
        other => format!("function {other:#x}"),
    };
    writeln!(out, "\n  [{}] {} ({kind})", entity.id, entity.name)?;
    if let Some(node) = &entity.devnode {
        writeln!(out, "    node: {}", node.display())?;
    }
    let device = entity.device.as_ref();
    if let Some(of_node) = device.and_then(|d| d.of_node.as_ref()) {
        writeln!(out, "    of_node: {} [{}]", of_node.path, joined(&of_node.compatible))?;
    }
    if let Some(i2c) = device.and_then(|d| d.i2c) {
        writeln!(out, "    i2c: {i2c}")?;
    }

    // Opening a CAMSS video node powers the pipeline up, and another program may be
    // streaming. A subdevice can be read at any time, so only those are opened.
    let subdev = match &entity.devnode {
        Some(node) if entity.function != function::VIDEO_IO => match Subdev::open(node) {
            Ok(subdev) => Some(subdev),
            Err(e) => {
                writeln!(out, "    {e}")?;
                None
            }
        },
        _ => None,
    };
    for pad in graph.pads.iter().filter(|p| p.id.entity == entity.id) {
        write!(out, "    pad {} {}", pad.id.index, if pad.is_source { "source" } else { "sink" })?;
        // Not every pad has a format, for example those of statistics queues.
        if let Some(Ok(format)) = subdev.as_ref().map(|s| s.format(pad.id.index, Which::Active)) {
            write!(out, ": {format}")?;
        }
        writeln!(out)?;
        for link in graph.outgoing(entity.id).filter(|l| l.source == pad.id) {
            let sink = &graph.entities[&link.sink.entity];
            let state = match (link.enabled(), link.immutable()) {
                (true, true) => "enabled, fixed",
                (true, false) => "enabled",
                (false, _) => "disabled",
            };
            writeln!(out, "      -> {}:{} [{state}]", sink.name, link.sink.index)?;
        }
    }
    if let Some(subdev) = subdev.filter(|_| matches!(entity.function, function::SENSOR | function::LENS)) {
        for (name, id) in [
            ("exposure", control::EXPOSURE),
            ("analogue gain", control::ANALOGUE_GAIN),
            ("digital gain", control::DIGITAL_GAIN),
            ("vblank", control::VBLANK),
            ("hblank", control::HBLANK),
            ("focus", control::FOCUS_ABSOLUTE),
        ] {
            if let Ok(c) = subdev.control(id) {
                writeln!(out, "    {name}: {} ({} to {}, step {})", c.value, c.min, c.max, c.step)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> std::result::Result<Args, String> {
        parse_args(line.split_whitespace().map(String::from))
    }

    #[test]
    fn arguments() {
        assert_eq!(parse("--data d list").unwrap().data, Path::new("d"));
        let dump = parse("dump-graph --device /dev/media1 --raw").unwrap();
        assert!(dump.raw && dump.device.as_deref() == Some(Path::new("/dev/media1")));
        for bad in ["", "list list", "list --raw", "dump-graph --device", "stream"] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
    }
}
