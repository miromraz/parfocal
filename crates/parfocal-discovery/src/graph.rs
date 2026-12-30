use crate::{sysfs::device_number, Device, Result, Roots};
use parfocal_v4l2::{function, DeviceInfo, Link, MediaDevice, MediaTopology, Pad};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The device that owns the graph: a camera interface, a USB camera or a virtual driver.
#[derive(Debug, Clone)]
pub struct Bridge {
    pub info: DeviceInfo,
    pub device: Device,
}

impl Bridge {
    /// Empty when the device has no device tree node.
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
    /// Absent when the entity has no device node of its own.
    pub device: Option<Device>,
}

/// One sensor and the optional parts attached to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    /// The same on every boot, unlike entity ids and `/dev` numbers.
    pub id: String,
    pub sensor: u32,
    /// CSI-2 PHY the sensor is wired to, on platforms that name one.
    pub csiphy: Option<u32>,
    /// Focus motor. `None` means the kernel has not linked one to this sensor.
    pub lens: Option<u32>,
    /// V4L2 flash subdevice. Phones often have an LED class device instead,
    /// which the platform profile names.
    pub flash: Option<u32>,
}

/// A media device's entities, with the links between them as directed edges.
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

    /// Join a topology with what sysfs says about each of its device nodes.
    pub fn build(roots: &Roots, media: (u32, u32), info: DeviceInfo, topology: MediaTopology) -> Result<Self> {
        let mut entities = BTreeMap::new();
        for e in topology.entities {
            let device = e.devnode.map(|n| roots.device(n)).transpose()?;
            let devnode = e.devnode.and_then(|n| roots.devnode(n));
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

    /// Links that leave an entity.
    pub fn outgoing(&self, entity: u32) -> impl Iterator<Item = &Link> {
        self.links.iter().filter(move |l| l.source.entity == entity)
    }

    /// Every sensor in the graph. A missing lens or flash does not exclude it.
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

    /// An entity tied to `entity` by an ancillary link. The kernel creates these
    /// from the sensor's `lens-focus` and `flash-leds` properties.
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

    /// The first CSI-2 PHY after a sensor. A switch that two sensors share can be in between.
    fn csiphy(&self, sensor: u32) -> Option<u32> {
        let names = self.downstream(sensor).into_iter().filter_map(|id| Some(&self.entities.get(&id)?.name));
        names.filter_map(|name| name.rsplit_once("csiphy")).next()?.1.parse().ok()
    }

    /// An entity and all that its links lead to, enabled or not, nearest first.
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
