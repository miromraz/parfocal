mod controls;
mod params;
mod pool;

use crate::{photos::name_of, BufferOffer, CameraDescription, Frontend, FrontendEvent, SAME_APP};
use parfocal_3a::FocusState;
use parfocal_discovery::Facing;
use pipewire::{
    context::ContextRc,
    core::{CoreRc, Listener},
    main_loop::MainLoopRc,
    properties::properties,
    spa::{param::ParamType, pod::Pod, utils::Direction},
    stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState},
};
use pool::Pool;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    os::fd::BorrowedFd,
    rc::Rc,
    time::{Duration, Instant},
};

type Handler = Rc<RefCell<dyn FnMut(FrontendEvent<'_>) -> io::Result<()>>>;

struct State {
    camera: CameraDescription,
    handler: Handler,
    pool: Option<Pool>,
    failure: Option<io::Error>,
    properties: controls::Properties,
    /// Only what was set since the last stream ended.
    fresh: controls::Properties,
    ended: Option<Instant>,
}

impl State {
    fn stop(&mut self) -> io::Result<()> {
        if self.pool.take().is_some() {
            self.ended = Some(Instant::now());
            self.fresh = Default::default();
            (self.handler.borrow_mut())(FrontendEvent::Stop { camera: &self.camera.id })?;
        }
        Ok(())
    }

    fn negotiate(&mut self, stream: &Stream, pod: Option<&Pod>) -> io::Result<()> {
        self.stop()?;
        let Some(pod) = pod else {
            return Ok(());
        };
        let choice = params::parse(&self.camera, pod)?;
        if self.ended.is_none_or(|at| at.elapsed() > SAME_APP) {
            self.properties = self.fresh;
            self.control(false)?;
        }
        let mut buffers = BufferOffer { mapped: !choice.dma, ..Default::default() };
        (self.handler.borrow_mut())(FrontendEvent::Start {
            camera: &self.camera.id,
            mode: choice.mode,
            buffers: &mut buffers,
        })?;
        let count = buffers.buffers.len();
        match Pool::new(choice, buffers.buffers) {
            Ok(pool) => self.pool = Some(pool),
            Err(e) => {
                (self.handler.borrow_mut())(FrontendEvent::Stop { camera: &self.camera.id })?;
                return Err(e);
            }
        }
        let bytes = choice.buffers(count)?;
        stream.update_params(&mut params::pods(&bytes)?).map_err(io::Error::other)
    }

    fn set_properties(&mut self, pod: &Pod) -> io::Result<()> {
        let focus = self.properties.update(&self.camera, pod);
        self.fresh.update(&self.camera, pod);
        self.control(focus)
    }

    fn control(&mut self, focus: bool) -> io::Result<()> {
        let controls = self.properties.controls();
        (self.handler.borrow_mut())(FrontendEvent::Control { camera: &self.camera.id, controls, focus })
    }

    fn collect(&mut self, stream: &Stream, core: &CoreRc) -> io::Result<()> {
        if let Some(error) = self.failure.take() {
            return Err(error);
        }
        if let Some(pool) = &mut self.pool {
            pool.collect(stream, core, |buffer| {
                (self.handler.borrow_mut())(FrontendEvent::Released { camera: &self.camera.id, buffer })
            })?;
        }
        Ok(())
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// Unregister callbacks before dropping the stream, and keep the pool alive until then.
struct Node {
    _listener: StreamListener<Rc<RefCell<State>>>,
    stream: StreamRc,
    state: Rc<RefCell<State>>,
}

pub(crate) fn node_name(id: &str) -> String {
    use std::fmt::Write;
    let mut name = String::from("parfocal.");
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            name.push(b as char);
        } else {
            write!(name, "_{b:02x}").unwrap();
        }
    }
    name
}

impl Node {
    fn new(core: &CoreRc, camera: &CameraDescription, handler: Handler) -> io::Result<Self> {
        let name = node_name(&camera.id);
        let mut props = properties! {
            "node.name"=>name.as_str(),
            "node.description"=>camera.name.as_str(),
            "media.class"=>"Video/Source",
            "media.type"=>"Video",
            "media.role"=>"Camera",
            "node.pause-on-idle"=>"true",
            // The pool does this. WirePlumber's timer goes on while somebody comes back and the camera
            // opens, and then takes the new client's buffers away.
            "session.suspend-timeout-seconds"=>"0",
            "priority.session"=>camera.priority(),
            // packaging/wireplumber/parfocal.lua hides what other monitors publish of the same hardware.
            "parfocal.camera"=>camera.id.as_str(),
            "device.devids"=>format!("{:?}", camera.nodes),
        };
        if let Some(facing) = camera.facing {
            props.insert(
                "api.libcamera.location",
                match facing {
                    Facing::Front => "front",
                    Facing::Back => "back",
                    Facing::External => "external",
                },
            );
        }
        props.insert("api.libcamera.scaler-crop-maximum", controls::area(camera));
        if let Some(rotation) = camera.rotation {
            props.insert("api.libcamera.rotation", rotation.to_string());
        }
        let stream = StreamRc::new(core.clone(), &name, props).map_err(io::Error::other)?;
        let state = Rc::new(RefCell::new(State {
            camera: camera.clone(),
            handler,
            pool: None,
            failure: None,
            properties: Default::default(),
            fresh: Default::default(),
            ended: None,
        }));
        let listener = stream
            .add_local_listener_with_user_data(state.clone())
            .io_changed(|_, _, id, area, size| pool::camera_clock(id, area, size))
            .param_changed(|stream, state, id, pod| {
                if id == ParamType::Format.as_raw() {
                    let mut s = state.borrow_mut();
                    if let Err(e) = s.negotiate(stream, pod) {
                        s.failure = Some(e);
                    }
                } else if id == ParamType::Props.as_raw() {
                    if let Some(Err(e)) = pod.map(|pod| state.borrow_mut().set_properties(pod)) {
                        eprintln!("parfocald: controls: {e}");
                    }
                }
            })
            .add_buffer(|_, state, raw| {
                let mut s = state.borrow_mut();
                if let Err(e) = s.pool.as_mut().ok_or_else(params::invalid).and_then(|pool| pool.add(raw)) {
                    s.failure = Some(e);
                }
            })
            .remove_buffer(|_, state, raw| {
                if let Some(pool) = &mut state.borrow_mut().pool {
                    pool.remove(raw);
                }
            })
            .state_changed(|_, state, _, new| {
                // Deliberate removal drops the listener before the stream.
                let error = match new {
                    StreamState::Unconnected => io::Error::from(io::ErrorKind::NotConnected),
                    StreamState::Error(message) => io::Error::other(message),
                    _ => return,
                };
                state.borrow_mut().failure.get_or_insert(error);
            })
            .register()
            .map_err(io::Error::other)?;
        let mut formats = params::formats(camera)?;
        formats.extend(controls::infos(camera)?);
        stream
            .connect(
                Direction::Output,
                None,
                StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS,
                &mut params::pods(&formats)?,
            )
            .map_err(io::Error::other)?;
        Ok(Self { _listener: listener, stream, state })
    }
}

struct Connection {
    nodes: HashMap<String, Node>,
    _listener: Listener,
    core: CoreRc,
    lost: Rc<Cell<bool>>,
}

pub struct PipeWireFrontend {
    connection: Option<Connection>,
    context: ContextRc,
    main: MainLoopRc,
    handler: Handler,
    cameras: HashMap<String, CameraDescription>,
    retry: Instant,
    failed: Option<String>,
}

impl PipeWireFrontend {
    /// Events run synchronously on the caller's thread. Do not reenter the frontend.
    pub fn new(handler: impl FnMut(FrontendEvent<'_>) -> io::Result<()> + 'static) -> io::Result<Self> {
        pipewire::init();
        let main = MainLoopRc::new(None).map_err(io::Error::other)?;
        let context = ContextRc::new(&main, None).map_err(io::Error::other)?;
        let mut frontend = Self {
            connection: None,
            context,
            main,
            handler: Rc::new(RefCell::new(handler)),
            cameras: HashMap::new(),
            retry: Instant::now(),
            failed: None,
        };
        frontend.connect()?;
        Ok(frontend)
    }

    fn connect(&mut self) -> io::Result<()> {
        let core = self.context.connect_rc(None).map_err(io::Error::other)?;
        let lost = Rc::new(Cell::new(false));
        let flag = lost.clone();
        let listener = core
            .add_listener_local()
            .error(move |id, _, code, _| {
                if id == 0 && code < 0 {
                    flag.set(true);
                }
            })
            .register();
        self.connection = Some(Connection { nodes: HashMap::new(), _listener: listener, core, lost });
        self.retry = Instant::now();
        self.restore_nodes();
        Ok(())
    }

    fn restore_nodes(&mut self) {
        let Some(conn) = &mut self.connection else { return };
        if conn.nodes.len() == self.cameras.len() || Instant::now() < self.retry {
            return;
        }
        self.retry = Instant::now() + Duration::from_secs(1);
        for (id, camera) in &self.cameras {
            if conn.nodes.contains_key(id) {
                continue;
            }
            match Node::new(&conn.core, camera, self.handler.clone()) {
                Ok(node) => {
                    conn.nodes.insert(id.clone(), node);
                }
                Err(e) => eprintln!("parfocald: {id}: cannot recreate node: {e}"),
            }
        }
    }

    #[cfg(feature = "dbus")]
    pub(crate) fn streams(&self) -> impl Iterator<Item = (&str, &Stream, String)> {
        let nodes = self.connection.iter().flat_map(|c| &c.nodes);
        nodes.map(|(id, node)| (id.as_str(), &*node.stream, node.state.borrow().camera.priority()))
    }

    /// `None` while the camera is off or without autofocus.
    pub fn set_focus_state(&self, id: &str, state: Option<FocusState>) {
        let Some(node) = self.connection.as_ref().and_then(|c| c.nodes.get(id)) else { return };
        let state = state.map_or("", name_of);
        let key = "api.libcamera.af-state";
        if node.stream.properties().get(key).unwrap_or_default() != state {
            pool::update_properties(&node.stream, &properties! { key => state });
        }
    }

    pub fn poll_fd(&self) -> BorrowedFd<'_> {
        self.main.loop_().fd()
    }

    pub fn failed_camera(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// Call it on readability and once per frame, also when the pool is exhausted, and periodically
    /// while disconnected. The poll descriptor stays valid.
    pub fn dispatch(&mut self) -> io::Result<()> {
        self.failed = None;
        self.restore_nodes();
        let Some(conn) = &mut self.connection else {
            if Instant::now() >= self.retry {
                self.retry = Instant::now() + Duration::from_secs(1);
                return self.connect();
            }
            return Ok(());
        };
        let res = self.main.loop_().iterate(Duration::ZERO);
        if conn.lost.get() || res < 0 {
            self.connection = None;
            self.retry = Instant::now() + Duration::from_millis(250);
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        for (id, node) in &conn.nodes {
            let result = node.state.borrow_mut().collect(&node.stream, &conn.core);
            if let Err(e) = result {
                let id = id.clone();
                if node.stream.state() != StreamState::Unconnected || node.state.borrow().pool.is_some() {
                    self.failed = Some(id.clone());
                }
                self.end_stream(&id)?;
                return Err(io::Error::new(e.kind(), format!("{id}: {e}")));
            }
        }
        Ok(())
    }
}

impl Frontend for PipeWireFrontend {
    fn add_camera(&mut self, camera: CameraDescription) -> io::Result<()> {
        if self.cameras.contains_key(&camera.id) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if camera.id.is_empty() || camera.name.contains('\0') {
            return Err(params::invalid());
        }
        if let Some(conn) = &mut self.connection {
            conn.nodes.insert(camera.id.clone(), Node::new(&conn.core, &camera, self.handler.clone())?);
        } else {
            params::formats(&camera)?;
        }
        self.cameras.insert(camera.id.clone(), camera);
        Ok(())
    }
    fn remove_camera(&mut self, id: &str) -> io::Result<()> {
        self.cameras.remove(id).ok_or(io::ErrorKind::NotFound)?;
        if let Some(conn) = &mut self.connection {
            conn.nodes.remove(id);
        }
        Ok(())
    }
    fn end_stream(&mut self, id: &str) -> io::Result<()> {
        self.cameras.get(id).ok_or(io::ErrorKind::NotFound)?;
        if let Some(conn) = &mut self.connection {
            if let Some(node) = conn.nodes.remove(id) {
                if node.stream.state() != StreamState::Unconnected {
                    pool::stream_error(&node.stream);
                }
            }
            self.retry = Instant::now();
            self.restore_nodes();
        }
        Ok(())
    }
    fn publish(&mut self, id: &str, buffer: u32, sequence: u32, timestamp_ns: i64) -> io::Result<()> {
        let conn = self.connection.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        let node = conn.nodes.get(id).ok_or(io::ErrorKind::NotFound)?;
        let mut state = node.state.borrow_mut();
        let rotation = state.camera.rotation.unwrap_or_default();
        let pool = state.pool.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        if !pool.send(&node.stream, buffer, sequence, timestamp_ns, rotation)? {
            (self.handler.borrow_mut())(FrontendEvent::Released { camera: id, buffer })?;
        }
        Ok(())
    }
}
