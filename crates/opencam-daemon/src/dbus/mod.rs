//! Session controls. Only descriptions, settings and readings cross the thread boundary.

mod camera;
#[cfg(test)]
mod tests;
mod torch;

use crate::{CameraDescription, Daemon, PipeWireFrontend, SoftIspCamera, Status};
use camera::Camera;
use opencam_3a::Manual;
use opencam_discovery::{Profiles, Roots};
use std::{
    io,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixDatagram,
    },
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use torch::Torch;
use zbus::{connection::Builder, fdo, object_server::Interface, Connection};

const ROOT: &str = "/local/opencam/OpenCam1";
const INTERVAL: Duration = Duration::from_millis(250);
const CAPACITY: usize = 32;

enum Command {
    Set(String, Manual),
    Focus(String),
    Prefer(String),
}

#[derive(Clone)]
struct Requests {
    commands: SyncSender<Command>,
    wake: Arc<UnixDatagram>,
}

impl Requests {
    fn send(&self, command: Command) -> fdo::Result<()> {
        self.commands.try_send(command).map_err(|_| fdo::Error::LimitsExceeded("camera queue is full".into()))?;
        // A full socket already wakes poll().
        let _ = self.wake.send(&[1]);
        Ok(())
    }
}

struct Manager {
    requests: Requests,
    cameras: Vec<String>,
    preferred: String,
    torch: Arc<Mutex<Option<Torch>>>,
}

fn no_torch() -> fdo::Error {
    fdo::Error::NotSupported("no flash LED in this platform profile".into())
}

#[zbus::interface(name = "local.opencam.OpenCam1")]
impl Manager {
    #[zbus(property)]
    fn default_camera(&self) -> &str {
        &self.preferred
    }

    #[zbus(property)]
    fn set_default_camera(&mut self, id: String) -> fdo::Result<()> {
        if !id.is_empty() && !self.cameras.contains(&id) {
            return Err(fdo::Error::InvalidArgs("expected a camera Id or the empty string".into()));
        }
        self.requests.send(Command::Prefer(id.clone()))?;
        self.preferred = id;
        Ok(())
    }

    #[zbus(property)]
    fn torch(&self) -> fdo::Result<f64> {
        self.torch.lock().unwrap().as_ref().ok_or_else(no_torch)?.get()
    }

    #[zbus(property)]
    fn set_torch(&mut self, value: f64) -> fdo::Result<()> {
        self.torch.lock().unwrap().as_mut().ok_or_else(no_torch)?.set(value)
    }
}

type Snapshot = Vec<(CameraDescription, Option<Status>)>;

/// The end of the connection owned by the camera thread.
pub struct Bus {
    wake: UnixDatagram,
    commands: Receiver<Command>,
    updates: SyncSender<Snapshot>,
    last: Snapshot,
    next: Instant,
    preferred: String,
    torch: Arc<Mutex<Option<Torch>>>,
}

impl Bus {
    pub fn start(profiles: &Profiles) -> Option<Self> {
        let board = Roots::default().board_compatible().ok()?;
        let led = profiles.platform(&board).and_then(|p| p.flash_led.as_deref()).and_then(Torch::new);
        match Builder::session().map_err(io::Error::other).and_then(|b| Self::spawn(b, led)) {
            Ok(bus) => Some(bus),
            Err(e) => {
                eprintln!("opencamd: D-Bus unavailable: {e}");
                None
            }
        }
    }

    fn spawn(builder: Builder<'static>, led: Option<Torch>) -> io::Result<Self> {
        let (wake, notify) = UnixDatagram::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let (tx, commands) = mpsc::sync_channel(CAPACITY);
        let (updates, rx) = mpsc::sync_channel(1);
        let torch = Arc::new(Mutex::new(led));
        let requests = Requests { commands: tx, wake: Arc::new(notify) };
        let manager = Manager { requests, cameras: vec![], preferred: String::new(), torch: torch.clone() };
        thread::Builder::new().name("opencam-bus".into()).spawn(move || {
            if let Err(e) = serve(builder, manager, rx) {
                eprintln!("opencamd: D-Bus unavailable: {e}");
            }
        })?;
        Ok(Self { wake, commands, updates, last: vec![], next: Instant::now(), preferred: String::new(), torch })
    }

    pub fn poll_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    /// Drain requests before PipeWire can start a camera.
    pub fn dispatch(&mut self, daemon: &mut Daemon<SoftIspCamera>, frontend: &PipeWireFrontend) {
        for _ in 0..CAPACITY {
            if self.wake.recv(&mut [0]).is_err() {
                break;
            }
        }
        let mut preference_changed = false;
        for command in self.commands.try_iter().take(CAPACITY) {
            match command {
                Command::Set(id, manual) => {
                    if let Some(camera) = daemon.camera(&id) {
                        camera.set_manual(manual);
                    }
                }
                Command::Focus(id) => {
                    if let Some(camera) = daemon.active(&id) {
                        camera.trigger_focus();
                    }
                }
                Command::Prefer(id) => {
                    self.preferred = id;
                    preference_changed = true;
                }
            }
        }
        if self.preferred.is_empty() && !preference_changed {
            return;
        }
        // Also covers nodes recreated after a server restart or a capture failure.
        for (id, stream) in frontend.streams() {
            let priority = if id == self.preferred { "1100" } else { "0" };
            if stream.properties().get("priority.session").unwrap_or("0") != priority {
                let props = pipewire::properties::properties! { "priority.session" => priority };
                // SAFETY: both the stream and the dictionary live across this synchronous call.
                unsafe { pipewire::sys::pw_stream_update_properties(stream.as_raw_ptr(), &props.as_raw().dict) };
            }
        }
    }

    /// Never wait for the bus. If the previous sample is still queued, retry next poll.
    pub fn publish<'a>(
        &mut self,
        daemon: &mut Daemon<SoftIspCamera>,
        cameras: impl Iterator<Item = &'a CameraDescription> + Clone,
    ) {
        let now = Instant::now();
        if now < self.next
            && cameras
                .clone()
                .map(|c| (&c.id, daemon.active(&c.id).is_some()))
                .eq(self.last.iter().map(|(c, status)| (&c.id, status.is_some())))
        {
            return;
        }
        let snapshot: Snapshot = cameras.map(|c| (c.clone(), daemon.active(&c.id).and_then(|s| s.status()))).collect();
        if !self.preferred.is_empty() && !snapshot.iter().any(|(c, _)| c.id == self.preferred) {
            self.preferred.clear();
        }
        if snapshot != self.last {
            if let Err(mpsc::TrySendError::Full(_)) = self.updates.try_send(snapshot.clone()) {
                return;
            }
            self.last = snapshot;
        }
        self.next = now + INTERVAL;
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        // Close the LED to new requests before switching it off, even if the bus stalls.
        self.torch.lock().unwrap().take();
    }
}

fn path(id: &str) -> String {
    use std::fmt::Write;
    let mut path = format!("{ROOT}/camera_");
    for b in id.bytes() {
        write!(path, "{b:02x}").unwrap();
    }
    path
}

fn serve(builder: Builder<'_>, manager: Manager, updates: Receiver<Snapshot>) -> zbus::Result<()> {
    let requests = manager.requests.clone();
    let builder = builder
        .serve_at(ROOT, fdo::ObjectManager)?
        .serve_at(ROOT, manager)?
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .name(Manager::name().to_string())?;
    // zbus runs its own executor for requests while we wait for new readings.
    let connection = async_io::block_on(builder.build())?;
    let mut published = vec![];
    for snapshot in updates {
        async_io::block_on(sync(&connection, &requests, &published, &snapshot))?;
        published = snapshot;
    }
    Ok(())
}

async fn sync(connection: &Connection, requests: &Requests, old: &Snapshot, new: &Snapshot) -> zbus::Result<()> {
    let server = connection.object_server();
    if old.iter().map(|(c, _)| &c.id).ne(new.iter().map(|(c, _)| &c.id)) {
        let manager = server.interface::<_, Manager>(ROOT).await?;
        let mut m = manager.get_mut().await;
        m.cameras = new.iter().map(|(c, _)| c.id.clone()).collect();
        if !m.preferred.is_empty() && !m.cameras.contains(&m.preferred) {
            m.preferred.clear();
            m.default_camera_changed(manager.signal_emitter()).await?;
        }
    }
    for (camera, _) in old {
        if !new.iter().any(|(c, _)| c == camera) {
            server.remove::<Camera, _>(path(&camera.id)).await?;
        }
    }
    for (description, status) in new {
        let path = path(&description.id);
        if let Some((_, previous)) = old.iter().find(|(c, _)| c == description) {
            if previous != status {
                let camera = server.interface::<_, Camera>(path).await?;
                camera.get_mut().await.update(*status, camera.signal_emitter()).await?;
            }
        } else {
            let camera = Camera {
                description: description.clone(),
                requests: requests.clone(),
                manual: Manual::default(),
                status: *status,
            };
            server.at(path, camera).await?;
        }
    }
    Ok(())
}
