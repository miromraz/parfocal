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
    error::Error,
    fs, io,
    os::fd::{AsFd, AsRawFd, RawFd},
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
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
    /// Media device and entity. They change when a driver is loaded again.
    hardware: (PathBuf, u32),
}

fn find_cameras(profiles: &Profiles) -> Result<Vec<(Published, SoftIspCamera)>> {
    let roots = Roots::default();
    let board = roots.board_compatible()?;
    let mut found = vec![];
    for path in roots.nodes("media")? {
        let graph = match MediaDevice::open(&path).map_err(Into::into).and_then(|m| MediaGraph::read(&roots, &path, &m))
        {
            Ok(graph) => Rc::new(graph),
            // A device can disappear between listing and opening.
            Err(e) => {
                eprintln!("opencamd: {}: {e}", path.display());
                continue;
            }
        };
        if profiles.bridge(&graph.bridge).map(|rule| rule.backend) != Some(BackendKind::QcomCamssRdi) {
            continue;
        }
        let device = SharedDevice::new(path.clone());
        for camera in graph.cameras() {
            let resolved = profiles.resolve(&board, &graph, &camera);
            let tuning = match &resolved.tuning {
                Some(file) => Some(Tuning::parse(&fs::read_to_string(&file.path)?)?),
                None => None,
            };
            let modes = output_modes(&camss::sizes(&graph, &camera)?);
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
            let new = Published { description, hardware: (path.clone(), camera.sensor) };
            found.push((new, SoftIspCamera::new(device.clone(), graph.clone(), camera, tuning)));
        }
    }
    Ok(found)
}

fn run(data: &std::path::Path) -> Result<()> {
    let profiles = Profiles::load(data)?;
    // Listen before looking, so that no change is missed.
    let monitor = Monitor::new()?;
    let daemon = Rc::new(RefCell::new(Daemon::default()));
    let handler = daemon.clone();
    let mut frontend = PipeWireFrontend::new(move |event| handler.borrow_mut().handle(event))?;
    let mut published = vec![];
    let mut look = true;
    loop {
        if std::mem::take(&mut look) {
            update(&profiles, &daemon, &mut frontend, &mut published)?;
        }

        let mut fds: Vec<RawFd> = vec![frontend.poll_fd().as_raw_fd(), monitor.as_fd().as_raw_fd()];
        let mut streaming = false;
        for Published { description: camera, .. } in &published {
            if let Some(stream) = daemon.borrow_mut().active(&camera.id) {
                fds.extend(stream.poll_fds().map(|fd| fd.as_raw_fd()));
                streaming = true;
            }
        }
        // While streaming, wake up to notice stalled sensors and returned buffers.
        wait(&fds, if streaming { 30 } else { 1000 })?;

        if let Err(e) = frontend.dispatch() {
            eprintln!("opencamd: {e}");
        }
        look = monitor.drain()?;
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
}

fn publish(frontend: &mut PipeWireFrontend, id: &str, f: &Finished) -> io::Result<()> {
    frontend.publish(id, f.buffer, f.sequence, f.timestamp_ns)
}

/// Compare the cameras with the published ones, and add or remove the difference.
fn update(
    profiles: &Profiles,
    daemon: &Rc<RefCell<Daemon<SoftIspCamera>>>,
    frontend: &mut PipeWireFrontend,
    published: &mut Vec<Published>,
) -> Result<()> {
    let mut found = find_cameras(profiles)?;
    let (keep, gone): (_, Vec<_>) = published.drain(..).partition(|old| found.iter().any(|(new, _)| new == old));
    *published = keep;
    for Published { description, .. } in gone {
        println!("removed: {}", description.name);
        frontend.remove_camera(&description.id)?;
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
    Ok(())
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
