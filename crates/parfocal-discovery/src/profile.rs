use crate::{sysfs::io_error, Bridge, Camera, Entity, Error, Facing, MediaGraph, Result};
use serde::Deserialize;
use std::{
    cmp::Reverse,
    fmt, fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    /// Raw frames from a Qualcomm CAMSS raw dump interface.
    QcomCamssRdi,
    /// An ISP with separate parameter and statistics queues.
    HardwareIsp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SoftIspMode {
    /// The backend delivers raw Bayer frames, so the GPU has to process them.
    Required,
    /// The backend delivers finished images.
    Off,
}

/// Selects a backend for a media device.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeRule {
    #[serde(default)]
    pub compatible: Vec<String>,
    /// Kernel driver name, used only for devices without a device tree node.
    pub driver: Option<String>,
    /// Groups related SoCs, so that one module rule can serve all of them.
    pub family: String,
    pub backend: BackendKind,
    pub softisp: SoftIspMode,
}

/// Facts about a board that the device tree does not carry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Platform {
    pub compatible: String,
    pub name: String,
    /// Name below `/sys/class/leds`.
    pub flash_led: Option<String>,
}

/// Tells apart sensors that share a compatible. Every given field has to match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleSelector {
    /// The end of the device tree path, in whole components.
    pub of_node: Option<String>,
    pub i2c_address: Option<u16>,
    pub csiphy: Option<u32>,
}

/// Settings for a sensor module. At most one of `board`, `soc` and `family` narrows
/// it down. None of them means the rule applies wherever the sensor is used.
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
    /// Replaces the device tree value. Leave it out unless that value is wrong or missing.
    pub facing: Option<Facing>,
    /// Replaces the device tree value. Leave it out unless that value is wrong or missing.
    pub rotation: Option<u32>,
    /// File name below `tuning/`.
    pub tuning: Option<String>,
    #[serde(default)]
    pub service: Vec<ControlService>,
}

/// Sockets of programs that decide exposure and white balance for one readout of a sensor, see
/// `docs/control-service.md`. Without them, or when one fails, our own control does it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlService {
    /// Width and height that the service was made for.
    pub readout: (u32, u32),
    /// Only for streams with this many frames per second. Without it, for those up to 30.
    pub fps: Option<u32>,
    /// The sensor merges several exposures itself, with `V4L2_CID_HDR_SENSOR_MODE`, and the service for
    /// `exposure` plans all of them. Only for recordings that ask for it.
    #[serde(default)]
    pub hdr: bool,
    /// Picture sizes to offer besides the usual ones, which only the readouts that name them give.
    /// Without them, 1920x1088 at 60 frames per second and 1280x736 above that.
    #[serde(default)]
    pub sizes: Vec<(u32, u32)>,
    /// Without it, our own control decides.
    #[serde(default)]
    pub exposure: PathBuf,
    /// Used for recordings instead.
    pub exposure_video: Option<PathBuf>,
    /// Used for recordings that are enlarged to more columns than the readout has.
    pub exposure_uhd: Option<PathBuf>,
    /// Used for recordings of 3264x1840, which have the most room for a stabiliser. A short exposure keeps
    /// pictures sharp that move a lot.
    pub exposure_steady: Option<PathBuf>,
    pub focus: Option<FocusSocket>,
    /// A program that corrects the lens shading. It needs `shading_light` in the tuning.
    pub shading: Option<PathBuf>,
    /// A program that finds faces. Those for exposure and focus have to know its answers.
    pub faces: Option<PathBuf>,
}

/// A program that moves the lens. It works with the decisions of the one for exposure.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FocusSocket {
    pub socket: PathBuf,
    /// Used for recordings instead.
    pub video: Option<PathBuf>,
    /// The program's lens position at the start, and the code for the lens driver there. Programs
    /// that greet with `A3H4` tell it themselves.
    #[serde(default)]
    pub start: (i32, i32),
}

/// How specific a matching rule is. Earlier variants win.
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

/// A camera with every setting filled in as far as the profiles and device tree allow.
#[derive(Debug, Clone)]
pub struct ResolvedCamera {
    pub label: Option<String>,
    pub facing: Option<Facing>,
    pub rotation: Option<u32>,
    /// `None` selects the built-in generic Bayer settings.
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
    /// Load `platforms/*.toml` below `data`, normally `/usr/share/parfocal`.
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
            if self.modules.iter().any(|q| {
                (&q.board, &q.soc, &q.family, &q.sensor, &q.at) == (&m.board, &m.soc, &m.family, &m.sensor, &m.at)
            }) {
                return Err(format!("module {}: another rule has the same match", m.sensor));
            }
            self.modules.push(m);
        }
        Ok(())
    }

    /// The board's own entry, most specific root compatible first.
    pub fn platform(&self, board: &[String]) -> Option<&Platform> {
        board.iter().find_map(|c| self.platforms.iter().find(|p| p.compatible == *c))
    }

    /// Match by device tree compatible. Without a device tree node, match by driver name.
    pub fn bridge(&self, bridge: &Bridge) -> Option<&BridgeRule> {
        if bridge.compatible().is_empty() {
            return self.bridges.iter().find(|b| b.driver.as_ref() == Some(&bridge.info.driver));
        }
        bridge.compatible().iter().find_map(|c| self.bridges.iter().find(|b| b.compatible.contains(c)))
    }

    /// Fill in each setting from the most specific matching rule that has it, so a
    /// board rule can name a module and leave its tuning to the sensor rule.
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

impl ModuleSelector {
    /// How many fields matched, or `None` if any of them did not.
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
