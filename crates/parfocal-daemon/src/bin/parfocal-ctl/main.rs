//! Diagnostic tool: shows what parfocal sees on this machine and captures raw frames.

mod calibrate;
mod capture;
mod delays;
mod dng;
mod import;

use parfocal_3a::Tuning;
use parfocal_discovery::{Entity, MediaGraph, Profiles, ResolvedCamera, Roots};
use parfocal_v4l2::{control, function, selection, MbusFormat, MediaDevice, Subdev, VideoNode, Which};
use std::{
    collections::HashSet,
    error::Error,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "\
usage: parfocal-ctl use parfocal|libcamera
       parfocal-ctl [--data DIR] list
       parfocal-ctl dump-graph [--device /dev/mediaN] [--raw]
       parfocal-ctl [--data DIR] import-stock [--from DIR]
       parfocal-ctl processor-files DIR
       parfocal-ctl [--data DIR] capture-raw --device CAMERA [--frames N] [--out DIR] [options]

use          choose who gives your apps the cameras, now and after a restart
list         show each camera with its matched backend, profile and tuning
dump-graph   show every entity and link, and the active formats of subdevices
  --raw      print the kernel's topology in the form the unit tests read
import-stock take the tuning of the cameras from the Android on this phone. Needs root.
             Android's partition is only read, and nothing is sent anywhere.
  --from     a directory with Android's vendor files instead, see docs/stock-tuning.md
processor-files DIR
             write the files that the driver of Qualcomm's picture processors loads on the
             Galaxy A52, see docs/processor-files.md. Files that exist are left alone.
capture-raw  save frames as the sensor sent them: native .bin, .toml facts and .dng
  --device   id or label from `list`
  --frames   how many frames to save (default 1)
  --skip     frames to drop first (default 0)
  --out      existing or new directory (default .)
  --full     the largest readout instead of the preview mode
  --exposure lines, --gain code, --digital-gain code, --vblank lines, --focus position:
             sensor settings in the driver's units, see dump-graph for the limits
measure-delays --device CAMERA
             find out how many frames the sensor needs to apply exposure and gain,
             for its tuning file. Point the camera at something with steady light.
calibrate-noise --device CAMERA    covered lens and uniform flat, five gains
calibrate-shading --device CAMERA  one flat for a monochrome camera
calibrate-colour --device CAMERA   flat and 24-patch chart in warm light, then daylight
             Follow the prompts. Updates the matched tuning file under --data.
--data DIR   profile directory (default /usr/share/parfocal)
";

struct Args {
    command: String,
    /// What stands behind `use` or `processor-files`.
    value: String,
    data: PathBuf,
    device: Option<PathBuf>,
    raw: bool,
    from: Option<PathBuf>,
    capture: capture::Options,
}

fn parse_args(args: impl Iterator<Item = String>) -> std::result::Result<Args, String> {
    let mut args = args.peekable();
    let mut parsed = Args {
        command: String::new(),
        value: String::new(),
        data: "/usr/share/parfocal".into(),
        device: None,
        raw: false,
        from: None,
        capture: Default::default(),
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        let number = |text: String| text.parse::<i32>().ok().filter(|n| *n >= 0).ok_or(format!("bad number {text}"));
        let capture = &mut parsed.capture;
        match arg.as_str() {
            "--data" => parsed.data = value()?.into(),
            "--device" => parsed.device = Some(value()?.into()),
            "--raw" => parsed.raw = true,
            "--frames" => capture.frames = number(value()?)? as u32,
            "--skip" => capture.skip = number(value()?)? as u32,
            "--out" => capture.out = value()?.into(),
            "--from" => parsed.from = Some(value()?.into()),
            "--full" => capture.full = true,
            "--exposure" => capture.controls.exposure_lines = Some(number(value()?)?),
            "--gain" => capture.controls.analogue_gain = Some(number(value()?)?),
            "--digital-gain" => capture.controls.digital_gain = Some(number(value()?)?),
            "--vblank" => capture.controls.vblank = Some(number(value()?)?),
            "--focus" => capture.controls.focus = Some(number(value()?)?),
            "use" | "processor-files" if parsed.command.is_empty() => {
                parsed.value = value()?;
                parsed.command = arg;
            }
            "list" | "dump-graph" | "capture-raw" | "measure-delays" | "calibrate-noise" | "calibrate-shading"
            | "calibrate-colour" | "import-stock"
                if parsed.command.is_empty() =>
            {
                parsed.command = arg
            }
            _ => return Err(format!("unexpected argument {arg}")),
        }
    }
    let capturing = parsed.command == "capture-raw";
    match parsed.command.as_str() {
        "" => Err("no command given".into()),
        "use" if !["parfocal", "libcamera"].contains(&parsed.value.as_str()) => {
            Err("use takes parfocal or libcamera".into())
        }
        "list" if parsed.device.is_some() => Err("list takes no --device".into()),
        c if (c.starts_with("calibrate-") || matches!(c, "capture-raw" | "measure-delays"))
            && parsed.device.is_none() =>
        {
            Err("--device is missing".into())
        }
        "capture-raw" if parsed.capture.frames == 0 => Err("--frames has to be at least 1".into()),
        c if parsed.from.is_some() && c != "import-stock" => Err("--from belongs to import-stock".into()),
        c if parsed.raw && c != "dump-graph" => Err("--raw belongs to dump-graph".into()),
        _ if !capturing && parsed.capture != Default::default() => Err("capture options need capture-raw".into()),
        _ => Ok(parsed),
    }
}

fn main() -> ExitCode {
    if std::env::args().skip(1).any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(reason) => {
            eprintln!("parfocal-ctl: {reason}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let out = &mut io::stdout().lock();
    let done = match args.command.as_str() {
        "use" => choose(&args.value),
        "processor-files" => write_programs(out, Path::new(&args.value)),
        "list" => list(out, &args),
        "dump-graph" => dump_graph(out, &args),
        "capture-raw" => capture::run(out, &args),
        "measure-delays" => delays::run(out, &args),
        "import-stock" => import::run(out, args.from.as_deref(), &args.data),
        _ => calibrate::run(out, &args),
    };
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        // `parfocal-ctl list | head` is not a failure.
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) => {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("parfocal-ctl: {e}");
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

fn read_tuning(out: &mut impl Write, camera: &ResolvedCamera, warn: bool) -> Result<Option<Tuning>> {
    let tuning = match &camera.tuning {
        Some(file) => Some(Tuning::parse(&std::fs::read_to_string(&file.path)?)?),
        None => None,
    };
    if warn {
        if let Some(warning) = Tuning::calibration_warning(tuning.as_ref()) {
            writeln!(out, "    {warning}")?;
        }
    }
    Ok(tuning)
}

/// A program that calls the D-Bus name would start a service that is only stopped or disabled.
fn choose(source: &str) -> Result<bool> {
    let commands: &[&[&str]] = match source {
        "parfocal" => &[&["unmask"], &["start"]],
        _ => &[&["mask", "--now"]],
    };
    for command in commands {
        if !Command::new("systemctl").arg("--user").args(*command).arg("parfocald.service").status()?.success() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_programs(out: &mut impl Write, to: &Path) -> Result<bool> {
    std::fs::create_dir_all(to)?;
    for (name, data) in parfocal_pipeline::programs() {
        match std::fs::File::create_new(to.join(&name)) {
            Ok(mut file) => file.write_all(&data)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => writeln!(out, "{name} exists, left alone")?,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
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
                eprintln!("parfocal-ctl: {}: {e}", path.display());
                complete = false;
                continue;
            }
        };
        in_graph.extend(graph.entities.values().filter_map(|e| e.devnode.clone()));
        let cameras = graph.cameras();
        let rule = profiles.bridge(&graph.bridge);
        if cameras.is_empty() && rule.is_none() {
            continue;
        }
        writeln!(out, "\n{} {} ({})", path.display(), graph.bridge.info.driver, graph.bridge.info.model)?;
        writeln!(out, "  compatible: {}", joined(graph.bridge.compatible()))?;
        match rule {
            Some(r) => writeln!(out, "  backend: {:?}, family {}, software ISP {:?}", r.backend, r.family, r.softisp)?,
            None => writeln!(out, "  backend: probed per sensor")?,
        }
        for camera in cameras {
            let resolved = profiles.resolve(&board, &graph, &camera);
            let sensor = &graph.entities[&camera.sensor];
            writeln!(out, "\n  {}", resolved.label.as_deref().unwrap_or(&sensor.name))?;
            writeln!(out, "    id: {}", camera.id)?;
            if rule.is_none() {
                match parfocal_pipeline::generic::sizes(&graph, &camera) {
                    Ok(_) => writeln!(out, "    backend: GenericRaw (sensor and video formats match)")?,
                    Err(e) => writeln!(out, "    backend: none ({e})")?,
                }
            }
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
            match &resolved.tuning {
                Some(t) => writeln!(out, "    tuning: {} (matched by {})", t.path.display(), t.tier)?,
                None => writeln!(out, "    tuning: built-in defaults")?,
            }
            if rule.is_none() {
                if let Err(e) = read_tuning(out, &resolved, true) {
                    writeln!(out, "    cannot read tuning: {e}")?;
                    complete = false;
                }
            }
        }
    }

    // Nodes without a media device, as from v4l2loopback. Those with a device tree entry are codecs
    // and scalers, and opening one can power it up.
    let mut header = false;
    for path in roots.nodes("video")?.into_iter().filter(|p| !in_graph.contains(p)) {
        if roots.device_at(&path)?.of_node.is_some() {
            continue;
        }
        let node = match VideoNode::open(&path) {
            Ok(node) => node,
            Err(e) if e.errno() == Some(libc::ENODEV) => continue,
            Err(e) => {
                eprintln!("parfocal-ctl: {e}");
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
                return Err(e);
            }
            eprintln!("parfocal-ctl: {}: {e}", path.display());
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

    // Another program may be streaming. A subdevice can be read at any time.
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
    if entity.function == function::VIDEO_IO {
        if let Some(Ok(formats)) = entity.devnode.as_ref().map(|p| VideoNode::open(p).and_then(|v| v.formats())) {
            writeln!(out, "    formats: {formats:?}")?;
        }
    }
    if let Some(subdev) = subdev.as_ref().filter(|_| entity.function == function::SENSOR) {
        for pad in graph.pads.iter().filter(|p| p.id.entity == entity.id && p.is_source) {
            dump_modes(out, subdev, pad.id.index)?;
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

/// TRY formats belong to this file handle, so a running camera is not disturbed.
fn dump_modes(out: &mut impl Write, sensor: &Subdev, pad: u16) -> Result<()> {
    for code in sensor.bus_codes(pad).unwrap_or_default() {
        for (width, height) in sensor.frame_sizes(pad, code).unwrap_or_default() {
            let mode = MbusFormat { width, height, code };
            write!(out, "    mode: {mode}")?;
            let crop = sensor
                .set_format(pad, Which::Try, mode)
                .and_then(|_| sensor.selection(pad, Which::Try, selection::CROP));
            match crop {
                Ok(c) => writeln!(out, ", reads {}x{} at {},{}", c.width, c.height, c.left, c.top)?,
                Err(_) => writeln!(out)?,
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
    #[ignore = "needs vimc, run with parfocal-v4l2/tests/vm/run.sh"]
    fn vimc_without_a_profile() -> Result<()> {
        let root = std::env::temp_dir().join(format!("parfocal-ctl-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        std::fs::create_dir(root.join("platforms"))?;
        let mut args = parse("list")?;
        args.data = root.clone();
        let mut out = vec![];
        assert!(list(&mut out, &args)?);
        let listing = String::from_utf8(out)?;
        assert!(listing.contains("GenericRaw"), "{listing}");
        assert!(listing.contains("gain, black_level, exposure_delay, gain_delay"), "{listing}");
        let id =
            listing.lines().filter_map(|s| s.trim().strip_prefix("id: ")).find(|id| id.ends_with("/Sensor A")).unwrap();
        let mut graph = vec![];
        assert!(dump_graph(&mut graph, &parse("dump-graph")?)?);
        assert!(String::from_utf8(graph)?.contains("Raw Capture 0"));
        let mut args = parse_args(["capture-raw", "--device", id, "--frames", "2"].into_iter().map(String::from))?;
        args.data = root.clone();
        args.capture.out = root.clone();
        let mut out = vec![];
        assert!(capture::run(&mut out, &args)?, "{}", String::from_utf8_lossy(&out));
        let files = std::fs::read_dir(&root)?.collect::<io::Result<Vec<_>>>()?;
        for extension in ["bin", "toml", "dng"] {
            let count = files
                .iter()
                .filter(|e| e.path().extension().is_some_and(|s| s == extension) && e.metadata().unwrap().len() > 0)
                .count();
            assert_eq!(count, 2, "{extension}");
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn processor_files_that_exist_stay() {
        let root = std::env::temp_dir().join(format!("parfocal-programs-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let mine = root.join("a52q-bps-still.bin");
        std::fs::write(&mine, "mine").unwrap();
        let mut out = vec![];
        assert!(write_programs(&mut out, &root).unwrap());
        assert_eq!(out, b"a52q-bps-still.bin exists, left alone\n");
        assert_eq!(std::fs::read(mine).unwrap(), b"mine");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), parfocal_pipeline::programs().len());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn arguments() {
        assert_eq!(parse("--data d list").unwrap().data, Path::new("d"));
        let dump = parse("dump-graph --device /dev/media1 --raw").unwrap();
        assert!(dump.raw && dump.device.as_deref() == Some(Path::new("/dev/media1")));
        let capture = parse("capture-raw --device Main --frames 5 --gain 32").unwrap().capture;
        assert_eq!((capture.frames, capture.controls.analogue_gain), (5, Some(32)));
        assert_eq!(parse("import-stock --from d").unwrap().from.as_deref(), Some(Path::new("d")));
        assert_eq!(parse("processor-files d").unwrap().value, "d");
        for bad in [
            "",
            "processor-files",
            "list list",
            "list --raw",
            "dump-graph --device",
            "stream",
            "capture-raw",
            "list --full",
            "list --from d",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
    }
}
