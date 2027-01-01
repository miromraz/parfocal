use crate::{sysfs::device_number, Device, Result, Roots};
use parfocal_v4l2::{function, DeviceInfo, Link, MediaDevice, MediaTopology, Pad};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
pub struct Bridge {
    pub info: DeviceInfo,
    pub device: Device,
}

impl Bridge {
    pub fn compatible(&self) -> &[String] {
        self.device.of_node.as_ref().map_or(&[], |n| &n.compatible)
    }
}

#[derive(Debug, Clone)]
pub struct Entity {
    pub id: u32,
    pub name: String,
    pub function: u32,
    pub devnode: Option<PathBuf>,
    pub device: Option<Device>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    /// The same on every boot, unlike entity ids and `/dev` numbers.
    pub id: String,
    pub sensor: u32,
    pub csiphy: Option<u32>,
    /// `None` means the kernel has not linked one to this sensor.
    pub lens: Option<u32>,
    /// Phones often have an LED class device instead, which the platform profile names.
    pub flash: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct MediaGraph {
    pub bridge: Bridge,
    pub entities: BTreeMap<u32, Entity>,
    pub pads: Vec<Pad>,
    pub links: Vec<Link>,
    ancillary: Vec<(u32, u32)>,
}

impl MediaGraph {
    pub fn read(roots: &Roots, path: &Path, media: &MediaDevice) -> Result<Self> {
        Self::build(roots, device_number(path)?, media.info()?, media.topology()?)
    }

    pub fn build(roots: &Roots, media: (u32, u32), info: DeviceInfo, topology: MediaTopology) -> Result<Self> {
        let mut entities = BTreeMap::new();
        for e in topology.entities {
            let devnode = e.devnode.and_then(|n| roots.devnode(n));
            let device = e.devnode.filter(|_| devnode.is_some()).map(|n| roots.device(n)).transpose()?;
            entities.insert(e.id, Entity { id: e.id, name: e.name, function: e.function, devnode, device });
        }
        Ok(Self {
            bridge: Bridge { info, device: roots.device(media)? },
            entities,
            pads: topology.pads,
            links: topology.links,
            ancillary: topology.ancillary,
        })
    }

    pub fn outgoing(&self, entity: u32) -> impl Iterator<Item = &Link> {
        self.links.iter().filter(move |l| l.source.entity == entity)
    }

    pub fn cameras(&self) -> Vec<Camera> {
        let sensors = self.entities.values().filter(|e| e.function == function::SENSOR);
        sensors
            .map(|e| Camera {
                id: match e.device.as_ref().and_then(|d| d.of_node.as_ref()) {
                    Some(node) => node.path.clone(),
                    None => format!("{}/{}/{}", self.bridge.info.driver, self.bridge.info.bus_info, e.name),
                },
                sensor: e.id,
                csiphy: self.csiphy(e.id),
                lens: self.companion(e.id, function::LENS),
                flash: self.companion(e.id, function::FLASH),
            })
            .collect()
    }

    /// Ancillary links come from the sensor's `lens-focus` and `flash-leds` properties.
    fn companion(&self, entity: u32, function: u32) -> Option<u32> {
        self.ancillary.iter().find_map(|&(a, b)| {
            let other = match entity {
                e if e == a => b,
                e if e == b => a,
                _ => return None,
            };
            (self.entities.get(&other)?.function == function).then_some(other)
        })
    }

    fn csiphy(&self, sensor: u32) -> Option<u32> {
        let phy = self
            .downstream(sensor)
            .into_iter()
            .filter_map(|id| self.entities.get(&id))
            .find(|e| e.function == function::FORMATTER)?;
        // The hardware port number for profile matching is only in the name.
        phy.name.rsplit_once("csiphy")?.1.parse().ok()
    }

    /// Shortest paths first. Do not follow an ISP, debayer or scaler to its processed output.
    pub fn raw_routes(&self, sensor: u32, busy: &HashSet<u32>) -> Vec<Vec<Link>> {
        let mut routes = vec![];
        let mut queue = VecDeque::from([(sensor, Vec::new())]);
        let mut seen = HashSet::new();
        while let Some((id, path)) = queue.pop_front() {
            if busy.contains(&id) || !seen.insert(id) {
                continue;
            }
            let Some(entity) = self.entities.get(&id).filter(|e| e.devnode.is_some()) else { continue };
            match entity.function {
                function::VIDEO_IO => {
                    routes.push(path);
                    continue;
                }
                function::BRIDGE | function::MUX | function::FORMATTER => (),
                function::SENSOR if id == sensor => (),
                _ => continue,
            }
            let mut links: Vec<_> = self.outgoing(id).filter(|l| l.enabled() || !l.immutable()).collect();
            links.sort_by_key(|l| !l.enabled());
            for link in links {
                let mut next = path.clone();
                next.push(*link);
                queue.push_back((link.sink.entity, next));
            }
        }
        routes
    }

    pub fn downstream(&self, entity: u32) -> Vec<u32> {
        let mut found = vec![entity];
        let mut next = 0;
        while let Some(&id) = found.get(next) {
            for link in self.outgoing(id) {
                if !found.contains(&link.sink.entity) {
                    found.push(link.sink.entity);
                }
            }
            next += 1;
        }
        found
    }
}
