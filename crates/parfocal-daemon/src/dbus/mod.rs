//! Session controls. Only descriptions, settings and readings cross the thread boundary.

mod camera;
mod photos;
#[cfg(test)]
mod tests;
mod torch;

use crate::{
    CameraDescription, Daemon, Flash, FrameReply, Order, Part, Picture, PipeWireFrontend, RawReply, Reply, Status,
    Worker,
};
use camera::Camera;
use parfocal_3a::Manual;
use parfocal_discovery::{Profiles, Roots};
use parfocal_pipeline::choice::Wish;
use photos::Photos;
use std::{
    collections::HashMap,
    io,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::{UnixDatagram, UnixStream},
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

const ROOT: &str = "/local/parfocal/Parfocal1";
const INTERVAL: Duration = Duration::from_millis(250);
const SOON: Duration = Duration::from_millis(30);
const RETRY: Duration = Duration::from_secs(2);
const CAPACITY: usize = 32;

enum Command {
    Set(String, u64, Manual),
    Focus(String, u64),
    Show(String, u64, Option<Part>),
    FocusOn(String, u64, Option<Part>),
    MeterOn(String, u64, Option<Part>),
    Prepare(String, u64, Wish, u32),
    PrepareVideo(String, u64, bool),
    Raws(String, u64, u32, RawReply),
    Expose(String, u64, Vec<(f64, f64)>),
    LeaveTones(String, u64, UnixStream),
    Photo(String, u64, Order, Flash, Reply),
    Raw(String, u64, FrameReply),
    Pictures(String, u64, async_channel::Sender<Vec<Picture>>),
    Prefer(String, Option<u64>, u64),
    Reconnect(SyncSender<Update>),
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
    cameras: HashMap<String, u64>,
    revision: u64,
    preferred: String,
    torch: Arc<Mutex<Option<Torch>>>,
}

fn no_torch() -> fdo::Error {
    fdo::Error::NotSupported("no flash LED in this platform profile".into())
}

#[zbus::interface(name = "local.parfocal.Parfocal1")]
impl Manager {
    #[zbus(property)]
    fn default_camera(&self) -> &str {
        &self.preferred
    }

    #[zbus(property)]
    fn set_default_camera(&mut self, id: String) -> fdo::Result<()> {
        let incarnation = self.cameras.get(&id).copied();
        if !id.is_empty() && incarnation.is_none() {
            return Err(fdo::Error::InvalidArgs("expected a camera Id or the empty string".into()));
        }
        self.requests.send(Command::Prefer(id.clone(), incarnation, self.revision + 1))?;
        self.revision += 1;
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

#[derive(Clone, PartialEq)]
struct Reading {
    description: CameraDescription,
    incarnation: u64,
    running: bool,
    transitions: u64,
    status: Option<Status>,
    manual: Manual,
}

#[derive(Clone, Default, PartialEq)]
struct Snapshot {
    cameras: Vec<Reading>,
    preferred: Option<u64>,
    revision: u64,
}

#[derive(Default)]
struct Update {
    snapshot: Snapshot,
    failures: Vec<(u64, String)>,
}

pub struct Bus {
    wake: UnixDatagram,
    commands: Receiver<Command>,
    updates: SyncSender<Update>,
    pending: Option<Update>,
    last: Snapshot,
    next: Instant,
    preferred: Option<u64>,
    revision: u64,
    torch: Arc<Mutex<Option<Torch>>>,
}

impl Bus {
    pub fn start(profiles: &Profiles) -> Option<Self> {
        let board = Roots::default().board_compatible().ok()?;
        let led = profiles.platform(&board).and_then(|p| p.flash_led.as_deref()).and_then(Torch::new);
        match Self::spawn(Builder::session, led) {
            Ok(bus) => Some(bus),
            Err(e) => {
                eprintln!("parfocald: D-Bus unavailable: {e}");
                None
            }
        }
    }

    fn spawn(
        builder: impl Fn() -> zbus::Result<Builder<'static>> + Send + 'static,
        led: Option<Torch>,
    ) -> io::Result<Self> {
        let (wake, notify) = UnixDatagram::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let (tx, commands) = mpsc::sync_channel(CAPACITY);
        let (updates, mut rx) = mpsc::sync_channel(1);
        let torch = Arc::new(Mutex::new(led));
        let requests = Requests { commands: tx, wake: Arc::new(notify) };
        let led = torch.clone();
        thread::Builder::new().name("parfocal-bus".into()).spawn(move || {
            let mut delay = RETRY;
            loop {
                let manager = Manager {
                    requests: requests.clone(),
                    cameras: HashMap::new(),
                    revision: 0,
                    preferred: String::new(),
                    torch: led.clone(),
                };
                let started = Instant::now();
                let Err(e) = builder().and_then(|b| serve(b, manager, &rx)) else { return };
                eprintln!("parfocald: D-Bus unavailable: {e}");
                if let Some(torch) = led.lock().unwrap().as_mut() {
                    torch.turn_off();
                }
                if started.elapsed() >= RETRY {
                    delay = RETRY;
                }
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_secs(30));
                let (tx, next) = mpsc::sync_channel(1);
                if requests.commands.send(Command::Reconnect(tx)).is_err() {
                    return;
                }
                let _ = requests.wake.send(&[1]);
                rx = next;
            }
        })?;
        Ok(Self {
            wake,
            commands,
            updates,
            pending: None,
            last: Snapshot::default(),
            next: Instant::now(),
            preferred: None,
            revision: 0,
            torch,
        })
    }

    pub fn poll_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    fn apply(&mut self, daemon: &mut Daemon<Worker>) -> bool {
        for _ in 0..CAPACITY {
            if self.wake.recv(&mut [0]).is_err() {
                break;
            }
        }
        let previous = self.preferred;
        for command in self.commands.try_iter().take(CAPACITY) {
            match command {
                Command::Set(id, n, manual) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().set_manual(manual);
                }
                Command::Focus(id, n) if daemon.incarnation(&id) == Some(n) => {
                    if let Some(camera) = daemon.active(&id) {
                        camera.apply(|c| c.trigger_focus());
                    }
                }
                Command::Show(id, n, part) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.show(part));
                }
                Command::FocusOn(id, n, part) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.focus_on(part));
                }
                Command::MeterOn(id, n, part) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.meter_on(part));
                }
                Command::Prepare(id, n, mode, lending) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| {
                        if let Err(e) = c.prepare_photos(mode, lending) {
                            eprintln!("{id}: {e}");
                        }
                    });
                }
                Command::PrepareVideo(id, n, hdr) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| {
                        if let Err(e) = c.prepare_video(hdr) {
                            eprintln!("{id}: {e}");
                        }
                    });
                }
                Command::Raws(id, n, count, reply) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.lend_raws(count, reply));
                }
                Command::Expose(id, n, frames) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| {
                        if let Err(e) = c.expose_raws(&frames) {
                            eprintln!("{id}: {e}");
                        }
                    });
                }
                Command::LeaveTones(id, n, to) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.leave_tones(to));
                }
                Command::Photo(id, n, order, flash, reply) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.take_photo(order, flash, reply));
                }
                Command::Raw(id, n, reply) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| c.take_raw(reply));
                }
                Command::Pictures(id, n, reply) if daemon.incarnation(&id) == Some(n) => {
                    daemon.camera(&id).unwrap().apply(move |c| drop(reply.try_send(c.pictures())));
                }
                Command::Prefer(id, n, revision) => {
                    self.revision = revision;
                    if daemon.incarnation(&id) == n {
                        self.preferred = n;
                    }
                }
                Command::Reconnect(updates) => {
                    self.updates = updates;
                    self.revision = 0;
                    self.last = Snapshot::default();
                    self.pending = None;
                }
                _ => {}
            }
        }
        previous != self.preferred
    }

    pub fn dispatch(&mut self, daemon: &mut Daemon<Worker>, frontend: &PipeWireFrontend) {
        let changed = self.apply(daemon);
        if !changed && self.preferred.is_none() {
            return;
        }
        // Also covers nodes recreated after a server restart or a capture failure.
        for (id, stream, usual) in frontend.streams() {
            let selected = self.preferred.is_some() && self.preferred == daemon.incarnation(id);
            let priority = if selected { "1100" } else { usual.as_str() };
            if stream.properties().get("priority.session") != Some(priority) {
                let props = pipewire::properties::properties! { "priority.session" => priority };
                // SAFETY: both the stream and the dictionary live across this synchronous call.
                unsafe { pipewire::sys::pw_stream_update_properties(stream.as_raw_ptr(), &props.as_raw().dict) };
            }
        }
    }

    pub fn failed(&mut self, id: &str, reason: &str) {
        if let Some(camera) = self.last.cameras.iter().find(|c| c.description.id == id) {
            let update = self.pending.get_or_insert_with(|| Update { snapshot: self.last.clone(), failures: vec![] });
            if update.failures.len() < CAPACITY {
                update.failures.push((camera.incarnation, reason.into()));
            }
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(update) = self.pending.take() {
            if let Err(mpsc::TrySendError::Full(update)) = self.updates.try_send(update) {
                self.pending = Some(update);
            }
        }
    }

    /// Never wait for the bus. If the previous sample is still queued, retry next poll.
    pub fn publish<'a>(
        &mut self,
        daemon: &mut Daemon<Worker>,
        cameras: impl Iterator<Item = &'a CameraDescription> + Clone,
    ) {
        let now = Instant::now();
        if self.last.revision == self.revision
            && self.last.cameras.len() == cameras.clone().count()
            && cameras.clone().zip(&self.last.cameras).all(|(c, last)| {
                let stream = daemon.active(&c.id).map(|s| s.status());
                daemon.incarnation(&c.id) == Some(last.incarnation)
                    && stream.as_ref().map(Option::is_some) == last.running.then_some(last.status.is_some())
                    && daemon.camera(&c.id).map_or(0, |s| s.collecting()) == last.transitions
                    && now + INTERVAL < self.next + pause(last.status.as_ref(), stream.flatten().as_ref())
            })
        {
            self.flush();
            return;
        }
        let cameras: Vec<_> = cameras
            .filter_map(|c| {
                let incarnation = daemon.incarnation(&c.id)?;
                Some(Reading {
                    transitions: daemon.camera(&c.id)?.collecting(),
                    description: c.clone(),
                    incarnation,
                    running: daemon.active(&c.id).is_some(),
                    status: daemon.active(&c.id).and_then(|s| s.status()),
                    manual: daemon.camera(&c.id)?.manual(),
                })
            })
            .collect();
        if !cameras.iter().any(|c| Some(c.incarnation) == self.preferred) {
            self.preferred = None;
        }
        let snapshot = Snapshot { cameras, preferred: self.preferred, revision: self.revision };
        if snapshot != self.last {
            self.pending.get_or_insert_default().snapshot = snapshot.clone();
            self.last = snapshot;
        }
        self.flush();
        self.next = now + INTERVAL;
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        // Close the LED to new requests before switching it off, even if the bus stalls.
        self.torch.lock().unwrap().take();
    }
}

/// The time between two reports. A program that waits for the light of a flash to settle has little of it.
fn pause(old: Option<&Status>, new: Option<&Status>) -> Duration {
    let (old, new) = match (old, new) {
        (Some(old), Some(new)) => (old, new),
        (None, None) => return INTERVAL,
        _ => return Duration::ZERO,
    };
    let near = |a: f64, b: f64| (a - b).abs() <= 0.01 * b.abs();
    let steady = old.focus_state == new.focus_state
        && near(old.exposure_us, new.exposure_us)
        && near(old.gain.into(), new.gain.into())
        && near(old.temperature_k.unwrap_or(0.0).into(), new.temperature_k.unwrap_or(0.0).into());
    if steady {
        INTERVAL
    } else {
        SOON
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

fn serve(builder: Builder<'_>, manager: Manager, updates: &Receiver<Update>) -> zbus::Result<()> {
    let requests = manager.requests.clone();
    let builder = builder
        .serve_at(ROOT, fdo::ObjectManager)?
        .serve_at(ROOT, manager)?
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .method_timeout(RETRY)
        .name(Manager::name().to_string())?;
    let connection = async_io::block_on(builder.build())?;
    let proxy = async_io::block_on(fdo::DBusProxy::new(&connection))?;
    let mut published = Snapshot::default();
    let mut check = Instant::now() + RETRY;
    loop {
        match updates.recv_timeout(check.saturating_duration_since(Instant::now())) {
            Ok(Update { snapshot, failures }) => {
                async_io::block_on(sync(&connection, &requests, &published, &snapshot, failures))?;
                published = snapshot;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // An idle camera may never send another update.
        if Instant::now() >= check {
            async_io::block_on(proxy.get_id())?;
            check = Instant::now() + RETRY;
        }
    }
}

async fn sync(
    connection: &Connection,
    requests: &Requests,
    old: &Snapshot,
    new: &Snapshot,
    failures: Vec<(u64, String)>,
) -> zbus::Result<()> {
    let server = connection.object_server();
    let changed = old.cameras.iter().map(|c| c.incarnation).ne(new.cameras.iter().map(|c| c.incarnation));
    if changed || old.revision != new.revision {
        let manager = server.interface::<_, Manager>(ROOT).await?;
        let mut m = manager.get_mut().await;
        m.cameras = new.cameras.iter().map(|c| (c.description.id.clone(), c.incarnation)).collect();
        // Reconcile rejected preferences without undoing a later Set still in the queue.
        if m.revision == new.revision {
            let selected = new.cameras.iter().find(|c| Some(c.incarnation) == new.preferred);
            let id = selected.map(|c| c.description.id.as_str()).unwrap_or_default();
            if m.preferred != id {
                m.preferred = id.into();
                m.default_camera_changed(manager.signal_emitter()).await?;
            }
        }
    }
    for camera in &old.cameras {
        if !new.cameras.iter().any(|c| c.incarnation == camera.incarnation) {
            server.remove::<Photos, _>(path(&camera.description.id)).await?;
            server.remove::<Camera, _>(path(&camera.description.id)).await?;
        }
    }
    for current in &new.cameras {
        let path = path(&current.description.id);
        if let Some(previous) = old.cameras.iter().find(|c| c.incarnation == current.incarnation) {
            if (previous.running, previous.status) != (current.running, current.status)
                || previous.transitions != current.transitions
            {
                let camera = server.interface::<_, Camera>(path).await?;
                let mut state = camera.get_mut().await;
                for _ in previous.transitions..current.transitions {
                    state.collecting = !state.collecting;
                    state.collecting_changed(camera.signal_emitter()).await?;
                }
                state.update(current.running, current.status, camera.signal_emitter()).await?;
            }
        } else {
            let camera = Camera {
                description: current.description.clone(),
                incarnation: current.incarnation,
                requests: requests.clone(),
                manual: current.manual,
                running: current.running,
                collecting: current.transitions % 2 == 1,
                status: current.status,
            };
            let photos = Photos {
                id: current.description.id.clone(),
                incarnation: current.incarnation,
                requests: requests.clone(),
            };
            server.at(path.as_str(), camera).await?;
            server.at(path, photos).await?;
        }
    }
    for (n, reason) in failures {
        if let Some(c) = new.cameras.iter().find(|c| c.incarnation == n) {
            let camera = server.interface::<_, Camera>(path(&c.description.id)).await?;
            Camera::failed(camera.signal_emitter(), &reason).await?;
        }
    }
    Ok(())
}
