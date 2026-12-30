use crate::{Error, Result};
use std::{
    fmt, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Where the kernel's file systems are mounted. Tests point these at a recorded tree.
#[derive(Debug, Clone)]
pub struct Roots {
    pub sys: PathBuf,
    pub dev: PathBuf,
    pub device_tree: PathBuf,
}

impl Default for Roots {
    fn default() -> Self {
        Self { sys: "/sys".into(), dev: "/dev".into(), device_tree: "/proc/device-tree".into() }
    }
}

/// Direction of the camera, from the `orientation` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Facing {
    Front,
    Back,
    External,
}

/// The device tree node behind a kernel device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfNode {
    /// Path below the tree's root, such as `soc@0/cci@ac4a000/i2c-bus@0/camera@1a`.
    /// It is the same on every boot and unique, even for two identical sensors.
    pub path: String,
    /// Most specific entry first.
    pub compatible: Vec<String>,
    pub facing: Option<Facing>,
    /// The `rotation` property in degrees. The kernel's `video-interface-devices`
    /// binding defines the direction.
    pub rotation: Option<u32>,
}

/// Bus numbers depend on probe order, so only `address` is safe to put in a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct I2cAddress {
    pub bus: u32,
    pub address: u16,
}

impl I2cAddress {
    /// Read a kernel device name such as `12-001a`. USB devices have similar names,
    /// such as `1-1`, but never four digits after the dash.
    fn parse(name: &str) -> Option<Self> {
        let (bus, address) = name.split_once('-').filter(|(_, address)| address.len() == 4)?;
        Some(Self { bus: bus.parse().ok()?, address: u16::from_str_radix(address, 16).ok()? })
    }
}

impl fmt::Display for I2cAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{:04x}", self.bus, self.address)
    }
}

/// The hardware device that a `/dev` node belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub sysfs: PathBuf,
    pub i2c: Option<I2cAddress>,
    /// Absent for USB cameras, virtual devices and machines without a device tree.
    pub of_node: Option<OfNode>,
}

impl Roots {
    /// The machine's own `compatible` list. Empty when there is no device tree.
    pub fn board_compatible(&self) -> Result<Vec<String>> {
        compatible(&self.device_tree)
    }

    /// Every `/dev/<prefix>N`, in numeric order.
    pub fn nodes(&self, prefix: &str) -> Result<Vec<PathBuf>> {
        let entries = fs::read_dir(&self.dev).map_err(io_error(&self.dev))?;
        let mut found: Vec<(u32, PathBuf)> = entries
            .flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.strip_prefix(prefix)?.parse().ok()?, e.path())))
            .collect();
        found.sort();
        Ok(found.into_iter().map(|(_, path)| path).collect())
    }

    /// `/dev` path for a device number, as named by the kernel.
    pub(crate) fn devnode(&self, (major, minor): (u32, u32)) -> Option<PathBuf> {
        let uevent = fs::read_to_string(self.sys.join(format!("dev/char/{major}:{minor}/uevent"))).ok()?;
        Some(self.dev.join(uevent.lines().find_map(|l| l.strip_prefix("DEVNAME="))?))
    }

    /// The hardware behind a `/dev` path.
    pub fn device_at(&self, path: &Path) -> Result<Device> {
        self.device(device_number(path)?)
    }

    pub(crate) fn device(&self, (major, minor): (u32, u32)) -> Result<Device> {
        let node = self.sys.join(format!("dev/char/{major}:{minor}"));
        let node = node.canonicalize().map_err(io_error(&node))?;
        // V4L2 nodes are class devices and link to their hardware through `device`.
        // Media nodes sit on the `media` bus, which has no such link: there is no
        // /sys/class/media, and the hardware is the parent directory.
        let sysfs = match node.join("device").canonicalize() {
            Ok(device) => device,
            Err(e) if e.kind() == io::ErrorKind::NotFound => node.parent().unwrap_or(&node).to_path_buf(),
            Err(e) => return Err(io_error(&node)(e)),
        };
        let i2c = sysfs.file_name().and_then(|name| I2cAddress::parse(name.to_str()?));
        Ok(Device { of_node: self.of_node(&sysfs)?, i2c, sysfs })
    }

    fn of_node(&self, device: &Path) -> Result<Option<OfNode>> {
        let node = match device.join("of_node").canonicalize() {
            Ok(node) => node,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(device)(e)),
        };
        let root = self.device_tree.canonicalize().map_err(io_error(&self.device_tree))?;
        let path = node.strip_prefix(&root).unwrap_or(&node).to_string_lossy().into_owned();
        let facing = match cell(&node, "orientation")? {
            Some(0) => Some(Facing::Front),
            Some(1) => Some(Facing::Back),
            Some(2) => Some(Facing::External),
            _ => None,
        };
        Ok(Some(OfNode { path, compatible: compatible(&node)?, facing, rotation: cell(&node, "rotation")? }))
    }
}

pub(crate) fn device_number(path: &Path) -> Result<(u32, u32)> {
    let rdev = fs::metadata(path).map_err(io_error(path))?.rdev();
    Ok((libc::major(rdev), libc::minor(rdev)))
}

pub(crate) fn io_error(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io { path: path.into(), source }
}

fn property(node: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let path = node.join(name);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(&path)(e)),
    }
}

fn compatible(node: &Path) -> Result<Vec<String>> {
    let bytes = property(node, "compatible")?.unwrap_or_default();
    let entries = bytes.split(|&b| b == 0).filter(|s| !s.is_empty());
    Ok(entries.map(|s| String::from_utf8_lossy(s).into_owned()).collect())
}

/// A property holding exactly one big-endian 32-bit cell.
fn cell(node: &Path, name: &str) -> Result<Option<u32>> {
    Ok(property(node, name)?.and_then(|b| b.try_into().ok()).map(u32::from_be_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn i2c_names() {
        assert_eq!(I2cAddress::parse("12-001a"), Some(I2cAddress { bus: 12, address: 0x1a }));
        for other in ["1-1", "1-1:1.0", "acb3000.isp", "video-mux", "usb-xhci"] {
            assert_eq!(I2cAddress::parse(other), None, "{other}");
        }
    }
}
