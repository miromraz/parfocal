//! Publishes every camera that has a backend as a PipeWire node, and opens the hardware only while
//! an app uses it.

use parfocal_3a::Tuning;
use parfocal_daemon::{
    flash, largest, output_modes, wait, CameraDescription, Daemon, Finished, Frontend, PipeWireFrontend, SharedDevice,
    SoftIspCamera, StockTuning, Worker,
};
use parfocal_discovery::{BackendKind, Camera, Facing, MediaGraph, Monitor, Profiles, Roots};
use parfocal_pipeline::{camss, generic};
use parfocal_v4l2::MediaDevice;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    error::Error,
    fs, io,
    os::{
        fd::{AsFd, AsRawFd, RawFd},
        unix::fs::MetadataExt,
    },
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "usage: parfocald [--data DIR] [--mains HZ]

--data DIR   profile directory (default /usr/share/parfocal)
--mains HZ   frequency of the mains, 50 or 60, so that lamps make no bands in the picture
             (default 50, 0 for no protection)
";

fn main() -> ExitCode {
    let mut data = PathBuf::from("/usr/share/parfocal");
    let mut mains_hz = Some(50);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--data", Some(dir)) => data = dir.into(),
            ("--mains", Some(hz)) if ["0", "50", "60"].contains(&hz.as_str()) => {
                mains_hz = hz.parse().ok().filter(|hz| *hz > 0);
            }
            _ => {
                eprint!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    match run(&data, mains_hz) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("parfocald: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(PartialEq)]
struct Published {
    description: CameraDescription,
    hardware: (PathBuf, Camera, BTreeMap<u32, Option<PathBuf>>),
}

/// Once a second while something is missing, because its driver can still be starting.
const QUICK_LOOKS: u32 = 5;
/// Nothing reports that a login made the devices accessible.
const SLOW: Duration = Duration::from_secs(10);

type Devices = HashMap<PathBuf, Arc<SharedDevice>>;

#[derive(Default)]
struct Scan {
    found: Vec<(Published, SoftIspCamera)>,
    unknown: Vec<(PathBuf, Option<String>)>,
    messages: Vec<String>,
}

fn find_cameras(profiles: &Profiles, mains_hz: Option<u32>, devices: &mut Devices) -> Result<Scan> {
    let roots = Roots::default();
    let board = roots.board_compatible()?;
    let mut scan = Scan::default();
    for path in roots.nodes("media")? {
        let graph = match MediaDevice::open(&path).map_err(Into::into).and_then(|m| MediaGraph::read(&roots, &path, &m))
        {
            Ok(graph) => Arc::new(graph),
            Err(e) => {
                scan.messages.push(format!("{}: {e}", path.display()));
                scan.unknown.push((path, None));
                continue;
            }
        };
        let device = devices.entry(path.clone()).or_insert_with(|| SharedDevice::new(path.clone()));
        let videos = graph
            .entities
            .values()
            .filter(|e| e.function == parfocal_v4l2::function::VIDEO_IO)
            .filter_map(|e| e.devnode.as_ref());
        let nodes: Vec<u64> = videos.filter_map(|n| fs::metadata(n).ok()).map(|m| m.rdev()).collect();
        for camera in graph.cameras() {
            let generic = match profiles.backend(&graph, &camera) {
                Some(BackendKind::QcomCamssRdi) => false,
                Some(BackendKind::GenericRaw) => true,
                _ => continue,
            };
            let mut resolved = profiles.resolve(&board, &graph, &camera);
            let mut tuning = resolved.tuning.as_ref().and_then(|file| {
                let text = fs::read_to_string(&file.path).map_err(|e| e.to_string());
                text.and_then(|t| Tuning::parse(&t).map_err(|e| e.to_string()))
                    .map_err(|e| scan.messages.push(format!("{}: {}: {e}", camera.id, file.path.display())))
                    .ok()
            });
            let limits = if generic {
                if let Some(tuning) = &mut tuning {
                    if resolved.tuning.as_ref().is_none_or(|f| f.tier != parfocal_discovery::Tier::Board) {
                        tuning.lens = None;
                    }
                }
                if let Some(warning) = Tuning::calibration_warning(tuning.as_ref()) {
                    scan.messages.push(format!("{}: {warning}", camera.id));
                }
                generic::sizes(&graph, &camera).map(|sizes| (sizes, camss::gain_codes(&graph, &camera).ok()))
            } else {
                camss::sizes(&graph, &camera).and_then(|s| Ok((s, Some(camss::gain_codes(&graph, &camera)?))))
            };
            let (sizes, codes) = match limits {
                Ok(limits) => limits,
                Err(e) => {
                    scan.messages.push(format!("{}: {e}", camera.id));
                    scan.unknown.push((path.clone(), Some(camera.id)));
                    continue;
                }
            };
            let processor = !generic
                && camss::processor(&graph, &camera)
                    .inspect_err(|e| scan.messages.push(format!("{}: {e}, the GPU makes the pictures", camera.id)))
                    .is_ok();
            if !processor {
                resolved.services.clear();
            }
            let stock = resolved
                .tuning
                .filter(|_| processor)
                .map_or_else(StockTuning::default, |t| StockTuning::scan(&t.path, |m| scan.messages.push(m)));
            let modes =
                [output_modes(&sizes), stock.output_modes(&sizes, &resolved.services, !camss::delivers_whole(&graph))]
                    .concat();
            let hdr_video = stock.merges(&sizes, &resolved.services);
            let Some(area) = largest(&sizes).filter(|_| !modes.is_empty()) else {
                scan.messages.push(format!("{}: no usable raw mode", camera.id));
                continue;
            };
            let flash = platform_led(profiles, &board)
                .filter(|_| resolved.facing == Some(Facing::Back) && !resolved.services.is_empty());
            let description = CameraDescription {
                id: camera.id.clone(),
                name: resolved.label.unwrap_or_else(|| graph.entities[&camera.sensor].name.clone()),
                facing: resolved.facing,
                rotation: resolved.rotation,
                modes,
                area,
                autofocus: camera.lens.and(tuning.as_ref().and_then(|t| t.lens)).is_some(),
                max_gain: tuning
                    .as_ref()
                    .and_then(|t| {
                        let (min, max) = codes?;
                        let min = if generic { min.max(t.gain.code(1.0)) } else { min };
                        t.gain.range((min, max))
                    })
                    .map_or(1, |r| r.1 as u32),
                // Only the phone exporters have been checked for coherent mmap reads.
                mappable: !generic,
                flash: flash.clone(),
                hdr_video,
                nodes: nodes.clone(),
            };
            let parts = graph.downstream(camera.sensor).into_iter().chain(camera.lens);
            let nodes = parts.map(|id| (id, graph.entities.get(&id).and_then(|e| e.devnode.clone()))).collect();
            let new = Published { description, hardware: (path.clone(), camera.clone(), nodes) };
            let mut camera = SoftIspCamera::new(device.clone(), graph.clone(), camera, tuning, area);
            camera.processor = processor;
            if generic {
                camera.use_generic();
            }
            camera.set_stock(stock);
            camera.services = resolved.services;
            camera.mains_hz = mains_hz;
            camera.flash = flash;
            scan.found.push((new, camera));
        }
    }
    Ok(scan)
}

fn platform_led(profiles: &Profiles, board: &[String]) -> Option<PathBuf> {
    flash::led(profiles.platform(board)?.flash_led.as_deref()?)
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn run(data: &std::path::Path, mains_hz: Option<u32>) -> Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only stores to a static atomic.
        if unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error().into());
        }
    }
    let profiles = Arc::new(Profiles::load(data)?);
    let board = Roots::default().board_compatible().unwrap_or_default();
    platform_led(&profiles, &board).iter().for_each(|led| flash::clear(led));
    // Listen before looking, so that no change is missed.
    let monitor = Monitor::new()?;
    let daemon = Rc::new(RefCell::new(Daemon::default()));
    let handler = daemon.clone();
    let mut frontend = PipeWireFrontend::new(move |event| handler.borrow_mut().handle(event))?;
    #[cfg(feature = "dbus")]
    let mut bus = parfocal_daemon::dbus::Bus::start(&profiles);
    let mut cameras = Cameras::default();
    let (mut look, mut looks) = (Some(Instant::now()), 0);
    let mut scan = None;
    while !STOP.load(Ordering::Relaxed) {
        if scan.is_none() && look.is_some_and(|at| at <= Instant::now()) {
            look = None;
            // Probing gain and focus takes the same driver locks as changing them.
            let (profiles, mut devices) = (profiles.clone(), cameras.devices.clone());
            scan = Some(std::thread::Builder::new().name("parfocal-scan".into()).spawn(move || {
                let result = find_cameras(&profiles, mains_hz, &mut devices).map_err(|e| e.to_string());
                (devices, result)
            })?);
        }
        if let Some(done) = scan.take_if(|job| job.is_finished()) {
            let (devices, result) = done.join().map_err(|_| "camera discovery panicked")?;
            cameras.devices = devices;
            let complete = cameras.update(result?, &daemon, &mut frontend)?;
            looks += 1;
            // The last parts of a new camera can come a moment after it.
            look = look.or_else(|| match complete {
                true if looks > 1 => None,
                false if looks > QUICK_LOOKS => Some(Instant::now() + SLOW),
                _ => Some(Instant::now() + Duration::from_secs(1)),
            });
        }
        let published = &cameras.published;

        let mut fds: Vec<RawFd> = vec![frontend.poll_fd().as_raw_fd(), monitor.as_fd().as_raw_fd()];
        #[cfg(feature = "dbus")]
        if let Some(bus) = &mut bus {
            bus.publish(&mut daemon.borrow_mut(), published.iter().map(|p| &p.description));
            fds.push(bus.poll_fd().as_raw_fd());
        }
        let mut streaming = false;
        for Published { description: camera, .. } in published {
            if let Some(stream) = daemon.borrow_mut().active(&camera.id) {
                fds.push(stream.poll_fd().as_raw_fd());
                streaming = true;
            }
        }
        wait(&fds, if streaming || scan.is_some() { 30 } else { 1000 })?;

        #[cfg(feature = "dbus")]
        if let Some(bus) = &mut bus {
            bus.dispatch(&mut daemon.borrow_mut(), &frontend);
        }
        if let Err(e) = frontend.dispatch() {
            eprintln!("parfocald: {e}");
            #[cfg(feature = "dbus")]
            if let (Some(bus), Some(id)) = (&mut bus, frontend.failed_camera()) {
                bus.failed(id, &e.to_string());
            }
        }
        if monitor.drain()? {
            (look, looks) = (Some(Instant::now()), 0);
        }
        for Published { description: camera, .. } in published {
            let done = daemon.borrow_mut().active(&camera.id).map(Worker::process);
            let result = match done {
                Some(Ok(frames)) => frames.iter().try_for_each(|f| publish(&mut frontend, &camera.id, f)),
                Some(Err(e)) => Err(e),
                None => Ok(()),
            };
            let focus = daemon.borrow_mut().active(&camera.id).and_then(|c| c.status()).and_then(|s| s.focus_state);
            frontend.set_focus_state(&camera.id, focus);
            if let Err(e) = result {
                eprintln!("parfocald: {}: {e}", camera.name);
                #[cfg(feature = "dbus")]
                if let Some(bus) = &mut bus {
                    bus.failed(&camera.id, &e.to_string());
                }
                if let Err(e) = frontend.end_stream(&camera.id) {
                    eprintln!("parfocald: {}: {e}", camera.name);
                }
            }
        }
    }
    drop(frontend);
    drop(daemon);
    let deadline = Instant::now() + Duration::from_secs(3);
    while cameras.devices.values().any(|d| d.busy()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn publish(frontend: &mut PipeWireFrontend, id: &str, f: &Finished) -> io::Result<()> {
    frontend.publish(id, f.buffer, f.sequence, f.timestamp_ns)
}

#[derive(Default)]
struct Cameras {
    published: Vec<Published>,
    devices: Devices,
    complaints: HashSet<String>,
}

impl Cameras {
    /// Returns false when something is missing that can work later.
    fn update(
        &mut self,
        scan: Scan,
        daemon: &Rc<RefCell<Daemon<Worker>>>,
        frontend: &mut PipeWireFrontend,
    ) -> Result<bool> {
        let Scan { mut found, unknown, mut messages } = scan;
        let mut complete = unknown.is_empty();
        let (keep, gone): (_, Vec<_>) =
            self.published.drain(..).partition(|old| stays(old, found.iter().map(|(new, _)| new), &unknown));
        self.published = keep;
        for Published { description, .. } in gone {
            println!("removed: {}", description.name);
            frontend.remove_camera(&description.id)?;
            // A driver rebind can change the device nodes under the same D-Bus object.
            #[cfg(feature = "dbus")]
            if let Some((_, replacement)) = found.iter_mut().find(|(new, _)| new.description == description) {
                if let Some(old) = daemon.borrow_mut().camera(&description.id) {
                    replacement.set_manual(old.manual());
                }
            }
            daemon.borrow_mut().unregister(&description.id);
        }
        found.retain(|(new, _)| !self.published.contains(new));
        for (new, stream) in found {
            let Published { description: camera, .. } = &new;
            let registered = daemon.borrow_mut().register(camera.id.clone(), vec![], Worker::new(stream)?);
            if let Err(e) = registered {
                messages.push(format!("{}: {e}", camera.id));
                continue;
            }
            if let Err(e) = frontend.add_camera(camera.clone()) {
                messages.push(format!("{}: {e}", camera.id));
                daemon.borrow_mut().unregister(&camera.id);
                complete = false;
                continue;
            }
            println!("found: {} ({})", camera.name, camera.id);
            self.published.push(new);
        }
        for message in messages.iter().filter(|m| !self.complaints.contains(*m)) {
            eprintln!("parfocald: {message}");
        }
        self.complaints = messages.into_iter().collect();
        Ok(complete)
    }
}

/// A camera that could not be read may only be busy, so apps keep it until a scan shows that it
/// is gone.
fn stays<'a>(
    old: &Published,
    mut found: impl Iterator<Item = &'a Published>,
    unknown: &[(PathBuf, Option<String>)],
) -> bool {
    let (path, id) = (&old.hardware.0, &old.description.id);
    found.any(|new| new == old) || unknown.iter().any(|(p, i)| p == path && i.as_ref().is_none_or(|i| i == id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs vimc, run with parfocal-v4l2/tests/vm/run.sh"]
    fn vimc_sensors_have_preview_modes_without_a_profile() -> Result<()> {
        let scan = find_cameras(&Profiles::default(), None, &mut Devices::new())?;
        let cameras: Vec<_> = scan.found.iter().filter(|(p, _)| p.description.id.starts_with("vimc/")).collect();
        assert_eq!(cameras.len(), 2, "{:?}", scan.messages);
        for (published, camera) in cameras {
            let d = &published.description;
            assert!(d.modes.iter().any(|m| (m.format.width, m.format.height) == (640, 480)));
            assert!(!d.autofocus && !camera.processor && !d.mappable);
            assert!(scan.messages.iter().any(|m| m.contains(&d.id) && m.contains("uncalibrated")));
        }
        Ok(())
    }

    fn published(id: &str, sensor: u32, node: &str) -> Published {
        let camera = Camera { id: id.into(), sensor, csiphy: None, lens: None, flash: None };
        let description = CameraDescription {
            id: id.into(),
            name: id.into(),
            facing: None,
            rotation: None,
            modes: vec![],
            area: (0, 0),
            autofocus: false,
            max_gain: 1,
            mappable: true,
            flash: None,
            hdr_video: false,
            nodes: vec![],
        };
        Published { description, hardware: ("/dev/media0".into(), camera, [(sensor, Some(node.into()))].into()) }
    }

    #[test]
    fn a_failed_scan_removes_no_camera() {
        let old = published("rear", 1, "/dev/v4l-subdev1");
        let path = PathBuf::from("/dev/media0");
        assert!(stays(&old, [&published("rear", 1, "/dev/v4l-subdev1")].into_iter(), &[]));
        assert!(!stays(&old, [&published("rear", 1, "/dev/v4l-subdev7")].into_iter(), &[]));
        assert!(!stays(&old, std::iter::empty(), &[]));
        assert!(stays(&old, std::iter::empty(), &[(path.clone(), None)]));
        assert!(stays(&old, std::iter::empty(), &[(path.clone(), Some("rear".into()))]));
        assert!(!stays(&old, std::iter::empty(), &[(path, Some("front".into()))]));
    }
}
