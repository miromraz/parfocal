use crate::{sysfs::io_error, Bridge, Camera, Entity, Error, Facing, MediaGraph, Result};
use serde::Deserialize;
use std::{
    cmp::Reverse,
    fmt, fs, io,
    os::unix::net::UnixStream,
    path::{Component, Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    QcomCamssRdi,
    GenericRaw,
    HardwareIsp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoftIspMode {
    Required,
    Off,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRule {
    #[serde(default)]
    pub compatible: Vec<String>,
    /// Used only for devices without a device tree node.
    pub driver: Option<String>,
    pub family: String,
    pub backend: BackendKind,
    pub softisp: SoftIspMode,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Platform {
    pub compatible: String,
    pub name: String,
    /// Name below `/sys/class/leds`.
    pub flash_led: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleSelector {
    pub of_node: Option<String>,
    pub i2c_address: Option<u16>,
    pub csiphy: Option<u32>,
}

/// At most one of `board`, `soc` and `family`. None of them: wherever the sensor is used.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleRule {
    pub board: Option<String>,
    /// The camera interface's compatible or the SoC entry of the root node.
    pub soc: Option<String>,
    pub family: Option<String>,
    pub sensor: String,
    #[serde(default)]
    pub at: ModuleSelector,
    pub label: Option<String>,
    pub facing: Option<Facing>,
    pub rotation: Option<u32>,
    pub tuning: Option<String>,
    #[serde(default)]
    pub service: Vec<ControlService>,
}

/// Sockets of programs that run 3A for one readout, see `docs/control-service.md`.
/// Without them, or when one fails, our own control does it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlService {
    pub readout: (u32, u32),
    /// Without it, for up to 30.
    pub fps: Option<u32>,
    /// The sensor merges several exposures itself, with `V4L2_CID_HDR_SENSOR_MODE`.
    #[serde(default)]
    pub hdr: bool,
    /// Picture sizes to offer besides the usual ones, which only the readouts that name them give.
    /// Without them, 1920x1088 at 60 frames per second and 1280x736 above that.
    #[serde(default)]
    pub sizes: Vec<(u32, u32)>,
    #[serde(default)]
    pub exposure: PathBuf,
    /// For recordings.
    pub exposure_video: Option<PathBuf>,
    /// For recordings that are enlarged to more columns than the readout has.
    pub exposure_uhd: Option<PathBuf>,
    /// For recordings of 3264x1840, with a short exposure against motion blur.
    pub exposure_steady: Option<PathBuf>,
    pub focus: Option<FocusSocket>,
    /// Needs `shading_light` in the tuning.
    pub shading: Option<PathBuf>,
    pub faces: Option<PathBuf>,
}

impl ControlService {
    pub fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
        use rustix::net::{connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
        let address = SocketAddrUnix::new(path)?;
        let fd = socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
        let socket = UnixStream::from(fd);
        // Linux uses the send timeout when a service's accept queue is full.
        socket.set_write_timeout(Some(timeout))?;
        connect(&socket, &address)?;
        Ok(socket)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FocusSocket {
    pub socket: PathBuf,
    /// For recordings.
    pub video: Option<PathBuf>,
    /// The program's lens position at the start, and the driver's code for it.
    /// Programs that greet with `A3H4` tell it themselves.
    #[serde(default)]
    pub start: (i32, i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Board,
    Soc,
    Family,
    Sensor,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Board => "board + sensor",
            Self::Soc => "SoC + sensor",
            Self::Family => "family + sensor",
            Self::Sensor => "sensor",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuningFile {
    pub path: PathBuf,
    pub tier: Tier,
}

#[derive(Debug, Clone)]
pub struct ResolvedCamera {
    pub label: Option<String>,
    pub facing: Option<Facing>,
    pub rotation: Option<u32>,
    /// `None` selects the built-in defaults.
    pub tuning: Option<TuningFile>,
    pub services: Vec<ControlService>,
}

#[derive(Debug, Default)]
pub struct Profiles {
    platforms: Vec<Platform>,
    bridges: Vec<BridgeRule>,
    modules: Vec<ModuleRule>,
    tuning_dir: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFile {
    platform: Option<Platform>,
    #[serde(default)]
    bridge: Vec<BridgeRule>,
    #[serde(default)]
    module: Vec<ModuleRule>,
}

impl Profiles {
    pub fn load(data: &Path) -> Result<Self> {
        let dir = data.join("platforms");
        let entries = fs::read_dir(&dir).map_err(io_error(&dir))?;
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.retain(|p| p.extension().is_some_and(|e| e == "toml"));
        paths.sort();
        let mut profiles = Self { tuning_dir: data.join("tuning"), ..Self::default() };
        for path in paths {
            let text = fs::read_to_string(&path).map_err(io_error(&path))?;
            profiles.add(&text).map_err(|reason| Error::Profile { path, reason })?;
        }
        Ok(profiles)
    }

    fn add(&mut self, text: &str) -> std::result::Result<(), String> {
        let file: ProfileFile = toml::from_str(text).map_err(|e| e.to_string())?;
        if let Some(p) = file.platform {
            if self.platforms.iter().any(|q| q.compatible == p.compatible) {
                return Err(format!("platform {} is already defined", p.compatible));
            }
            self.platforms.push(p);
        }
        for b in file.bridge {
            if b.compatible.is_empty() && b.driver.is_none() {
                return Err(format!("bridge rule for {} needs a compatible or a driver", b.family));
            }
            let clash = |q: &BridgeRule| {
                q.compatible.iter().any(|c| b.compatible.contains(c)) || (q.driver.is_some() && q.driver == b.driver)
            };
            if self.bridges.iter().any(clash) {
                return Err(format!("bridge rule for {} repeats a compatible or driver", b.family));
            }
            self.bridges.push(b);
        }
        for m in file.module {
            if [&m.board, &m.soc, &m.family].into_iter().flatten().count() > 1 {
                return Err(format!("module {}: give only one of board, soc and family", m.sensor));
            }
            if m.rotation.is_some_and(|r| !matches!(r, 0 | 90 | 180 | 270)) {
                return Err(format!("module {}: rotation has to be 0, 90, 180 or 270", m.sensor));
            }
            if let Some(path) = m.tuning.as_deref().map(Path::new) {
                if path.file_name().is_none()
                    || path.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir))
                {
                    return Err(format!("module {}: expected a file in the tuning directory", m.sensor));
                }
            }
            let fits = |n: u32| (2..=16384).contains(&n) && n % 2 == 0;
            if m.service.iter().flat_map(|s| &s.sizes).any(|&(w, h)| !fits(w) || !fits(h)) {
                return Err(format!("module {}: NV12 dimensions must be even and between 2 and 16384", m.sensor));
            }
            if self.modules.iter().any(|q| {
                (&q.board, &q.soc, &q.family, &q.sensor, &q.at) == (&m.board, &m.soc, &m.family, &m.sensor, &m.at)
            }) {
                return Err(format!("module {}: another rule has the same match", m.sensor));
            }
            self.modules.push(m);
        }
        Ok(())
    }

    pub fn platform(&self, board: &[String]) -> Option<&Platform> {
        board.iter().find_map(|c| self.platforms.iter().find(|p| p.compatible == *c))
    }

    /// Without a device tree node, match by driver name.
    pub fn bridge(&self, bridge: &Bridge) -> Option<&BridgeRule> {
        if bridge.compatible().is_empty() {
            return self.bridges.iter().find(|b| b.driver.as_ref() == Some(&bridge.info.driver));
        }
        bridge.compatible().iter().find_map(|c| self.bridges.iter().find(|b| b.compatible.contains(c)))
    }

    pub fn backend(&self, graph: &MediaGraph, camera: &Camera) -> Option<BackendKind> {
        if let Some(rule) = self.bridge(&graph.bridge) {
            return Some(rule.backend);
        }
        (!graph.raw_routes(camera.sensor, &Default::default()).is_empty()).then_some(BackendKind::GenericRaw)
    }

    /// Each setting comes from the most specific matching rule that has it.
    pub fn resolve(&self, board: &[String], graph: &MediaGraph, camera: &Camera) -> ResolvedCamera {
        let family = self.bridge(&graph.bridge).map(|b| b.family.clone());
        let soc: Vec<String> = graph.bridge.compatible().iter().chain(board).cloned().collect();
        let sensor = graph.entities.get(&camera.sensor);
        let node = sensor.and_then(|e| e.device.as_ref()).and_then(|d| d.of_node.as_ref());

        let mut rules: Vec<_> = self
            .modules
            .iter()
            .filter_map(|m| {
                let sensor_rank = position(&node?.compatible, &m.sensor)?;
                let (tier, rank) = match (&m.board, &m.soc, &m.family) {
                    (Some(b), ..) => (Tier::Board, position(board, b)?),
                    (_, Some(s), _) => (Tier::Soc, position(&soc, s)?),
                    (_, _, Some(f)) => (Tier::Family, family.iter().position(|have| have == f)?),
                    _ => (Tier::Sensor, 0),
                };
                let selected = m.at.matches(sensor?, camera)?;
                Some(((tier, rank, sensor_rank, Reverse(selected)), m))
            })
            .collect();
        rules.sort_by_key(|(rank, _)| *rank); // Stable: file order breaks a tie.

        ResolvedCamera {
            label: rules.iter().find_map(|(_, m)| m.label.clone()),
            facing: rules.iter().find_map(|(_, m)| m.facing).or(node.and_then(|n| n.facing)),
            rotation: rules.iter().find_map(|(_, m)| m.rotation).or(node.and_then(|n| n.rotation)),
            tuning: rules.iter().find_map(|((tier, ..), m)| {
                Some(TuningFile { path: self.tuning_dir.join(m.tuning.as_ref()?), tier: *tier })
            }),
            services: rules.iter().find(|(_, m)| !m.service.is_empty()).map_or(vec![], |(_, m)| m.service.clone()),
        }
    }
}

fn position(list: &[String], item: &str) -> Option<usize> {
    list.iter().position(|have| have == item)
}

#[cfg(test)]
#[test]
fn connecting_to_a_full_queue_times_out() {
    use std::{os::unix::net::UnixListener, sync::mpsc, thread};
    let path = std::env::temp_dir().join(format!("parfocal-{}-full.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    rustix::net::listen(&listener, 0).unwrap();
    let _first = UnixStream::connect(&path).unwrap();
    let (tx, rx) = mpsc::channel();
    let result = thread::scope(|scope| {
        scope.spawn(|| tx.send(ControlService::connect(&path, Duration::from_millis(50))).unwrap());
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(listener);
        result
    });
    fs::remove_file(path).unwrap();
    assert_eq!(result.unwrap().unwrap_err().kind(), io::ErrorKind::WouldBlock);
}

#[cfg(test)]
#[test]
fn module_tuning_stays_below_the_tuning_directory() {
    let add = |name| Profiles::default().add(&format!("[[module]]\nsensor='x'\ntuning='{name}'"));
    assert!(add("a/lens.toml").is_ok());
    for name in ["/dev/zero", "a/../../other", ""] {
        assert!(add(name).is_err());
    }
}

#[cfg(test)]
#[test]
fn service_sizes_have_to_fit_an_nv12_frame() {
    for size in ["4294967295, 720", "641, 480", "640, 481", "0, 480"] {
        let text = format!("[[module]]\nsensor='x'\n[[module.service]]\nreadout=[1280,720]\nsizes=[[{size}]]");
        assert!(Profiles::default().add(&text).is_err(), "{size}");
    }
}

impl ModuleSelector {
    fn matches(&self, sensor: &Entity, camera: &Camera) -> Option<usize> {
        let device = sensor.device.as_ref()?;
        let checks = [
            self.of_node
                .as_ref()
                .map(|want| device.of_node.as_ref().is_some_and(|n| Path::new(&n.path).ends_with(want))),
            self.i2c_address.map(|want| device.i2c.is_some_and(|i| i.address == want)),
            self.csiphy.map(|want| camera.csiphy == Some(want)),
        ];
        let given = checks.into_iter().flatten();
        given.clone().all(|ok| ok).then(|| given.count())
    }
}
