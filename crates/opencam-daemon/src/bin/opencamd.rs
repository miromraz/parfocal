//! The camera daemon. It publishes every camera that has a backend as a PipeWire node and
//! opens the hardware only while an app uses it.

use opencam_3a::Tuning;
use opencam_daemon::{
    output_modes, CameraDescription, Daemon, Finished, Frontend, PipeWireFrontend, SharedDevice, SoftIspCamera,
};
use opencam_discovery::{BackendKind, MediaGraph, Monitor, Profiles, Roots};
use opencam_pipeline::camss;
use opencam_v4l2::MediaDevice;
use std::{
    cell::RefCell,
    collections::HashMap,
    error::Error,
    fs, io,
    os::fd::{AsFd, AsRawFd, RawFd},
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

const USAGE: &str = "usage: opencamd [--data DIR]\n\n--data DIR   profile directory (default /usr/share/opencam)\n";

fn main() -> ExitCode {
    let mut data = PathBuf::from("/usr/share/opencam");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--data", Some(dir)) => data = dir.into(),
            _ => {
                eprint!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    match run(&data) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("opencamd: {e}");
            ExitCode::FAILURE
        }
    }
}

#[derive(PartialEq)]
struct Published {
    description: CameraDescription,
    /// Media device, sensor and all device nodes. They change when a driver is loaded again.
    hardware: (PathBuf, u32, Vec<Option<PathBuf>>),
}

/// How often to look again, once per second, for a camera whose driver is still starting.
const RETRIES: u32 = 5;

/// One owner per media device, also across scans.
type Devices = HashMap<PathBuf, Rc<SharedDevice>>;

/// The flag tells whether something failed that can work a moment later.
fn find_cameras(profiles: &Profiles, devices: &mut Devices) -> Result<(Vec<(Published, SoftIspCamera)>, bool)> {
    let roots = Roots::default();
    let board = roots.board_compatible()?;
    let (mut found, mut incomplete) = (vec![], false);
    for path in roots.nodes("media")? {
        let graph = match MediaDevice::open(&path).map_err(Into::into).and_then(|m| MediaGraph::read(&roots, &path, &m))
        {
            Ok(graph) => Arc::new(graph),
            // A device can disappear between listing and opening.
            Err(e) => {
                eprintln!("opencamd: {}: {e}", path.display());
                incomplete = true;
                continue;
            }
        };
        if profiles.bridge(&graph.bridge).map(|rule| rule.backend) != Some(BackendKind::QcomCamssRdi) {
            continue;
        }
        let device = devices.entry(path.clone()).or_insert_with(|| SharedDevice::new(path.clone()));
        let nodes: Vec<_> = graph.entities.values().map(|e| e.devnode.clone()).collect();
        for camera in graph.cameras() {
            let resolved = profiles.resolve(&board, &graph, &camera);
            // One bad file or sensor must not take the other cameras down.
            let tuning = resolved.tuning.as_ref().and_then(|file| {
                let text = fs::read_to_string(&file.path).map_err(|e| e.to_string());
                text.and_then(|t| Tuning::parse(&t).map_err(|e| e.to_string()))
                    .inspect_err(|e| eprintln!("opencamd: {}: {}: {e}", camera.id, file.path.display()))
                    .ok()
            });
            let modes = match camss::sizes(&graph, &camera) {
                Ok(sizes) => output_modes(&sizes),
                // The device node can appear after the media device.
                Err(e) => {
                    eprintln!("opencamd: {}: {e}", camera.id);
                    incomplete = true;
                    continue;
                }
            };
            if modes.is_empty() {
                eprintln!("opencamd: {}: no usable raw mode", camera.id);
                continue;
            }
            let description = CameraDescription {
                id: camera.id.clone(),
                name: resolved.label.unwrap_or_else(|| graph.entities[&camera.sensor].name.clone()),
                facing: resolved.facing,
                rotation: resolved.rotation,
                modes,
                // The ISP exports coherent memory.
                mappable: true,
            };
            let new = Published { description, hardware: (path.clone(), camera.sensor, nodes.clone()) };
            found.push((new, SoftIspCamera::new(device.clone(), graph.clone(), camera, tuning)));
        }
    }
    Ok((found, incomplete))
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn run(data: &std::path::Path) -> Result<()> {
    // Let the camera and torch owners clean up on shutdown.
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only stores to a static atomic.
        if unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error().into());
        }
    }
    let profiles = Profiles::load(data)?;
    // Listen before looking, so that no change is missed.
    let monitor = Monitor::new()?;
    let daemon = Rc::new(RefCell::new(Daemon::default()));
    let handler = daemon.clone();
    let mut frontend = PipeWireFrontend::new(move |event| handler.borrow_mut().handle(event))?;
    #[cfg(feature = "dbus")]
    let mut bus = opencam_daemon::dbus::Bus::start(&profiles);
    let (mut published, mut devices) = (vec![], Devices::new());
    let (mut look, mut retries, mut looked) = (true, RETRIES, Instant::now());
    while !STOP.load(Ordering::Relaxed) {
        if std::mem::take(&mut look) {
            let incomplete = update(&profiles, &daemon, &mut frontend, &mut published, &mut devices)?;
            retries = if incomplete { retries.saturating_sub(1) } else { 0 };
            looked = Instant::now();
        }

        let mut fds: Vec<RawFd> = vec![frontend.poll_fd().as_raw_fd(), monitor.as_fd().as_raw_fd()];
        #[cfg(feature = "dbus")]
        if let Some(bus) = &mut bus {
            bus.publish(&mut daemon.borrow_mut(), published.iter().map(|p| &p.description));
            fds.push(bus.poll_fd().as_raw_fd());
        }
        let mut streaming = false;
        for Published { description: camera, .. } in &published {
            if let Some(stream) = daemon.borrow_mut().active(&camera.id) {
                fds.extend(stream.poll_fds().map(|fd| fd.as_raw_fd()));
                streaming = true;
            }
        }
        // While streaming, wake up to notice stalled sensors and returned buffers.
        wait(&fds, if streaming { 30 } else { 1000 })?;

        #[cfg(feature = "dbus")]
        if let Some(bus) = &mut bus {
            bus.dispatch(&mut daemon.borrow_mut(), &frontend);
        }
        if let Err(e) = frontend.dispatch() {
            eprintln!("opencamd: {e}");
        }
        if monitor.drain()? {
            (look, retries) = (true, RETRIES);
        }
        look |= retries > 0 && looked.elapsed() >= Duration::from_secs(1);
        for Published { description: camera, .. } in &published {
            let done = daemon.borrow_mut().active(&camera.id).map(SoftIspCamera::process);
            let result = match done {
                Some(Ok(frames)) => frames.iter().try_for_each(|f| publish(&mut frontend, &camera.id, f)),
                Some(Err(e)) => Err(e),
                None => Ok(()),
            };
            if let Err(e) = result {
                eprintln!("opencamd: {}: {e}", camera.name);
                frontend.end_stream(&camera.id)?;
            }
        }
    }
    Ok(())
}

fn publish(frontend: &mut PipeWireFrontend, id: &str, f: &Finished) -> io::Result<()> {
    frontend.publish(id, f.buffer, f.sequence, f.timestamp_ns)
}

/// Compare the cameras with the published ones, and add or remove the difference. Returns
/// whether to look again soon.
fn update(
    profiles: &Profiles,
    daemon: &Rc<RefCell<Daemon<SoftIspCamera>>>,
    frontend: &mut PipeWireFrontend,
    published: &mut Vec<Published>,
    devices: &mut Devices,
) -> Result<bool> {
    let (mut found, incomplete) = find_cameras(profiles, devices)?;
    let (keep, gone): (_, Vec<_>) = published.drain(..).partition(|old| found.iter().any(|(new, _)| new == old));
    *published = keep;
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
    found.retain(|(new, _)| !published.contains(new));
    for (new, stream) in found {
        let description = &new.description;
        println!("found: {} ({})", description.name, description.id);
        daemon.borrow_mut().register(description.id.clone(), vec![], stream)?;
        frontend.add_camera(description.clone())?;
        published.push(new);
    }
    Ok(incomplete)
}

/// Wait until one of the descriptors is readable or the time is up.
fn wait(fds: &[RawFd], timeout_ms: i32) -> io::Result<()> {
    let mut list: Vec<_> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    // SAFETY: the array lives across the call and has the given length.
    if unsafe { libc::poll(list.as_mut_ptr(), list.len() as _, timeout_ms) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}
