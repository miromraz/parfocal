use crate::{abi, ioctl, open_rw, own_fd, text, Error, Result};
use std::{
    fmt,
    fs::File,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    path::Path,
    str::FromStr,
};

/// Entity functions used for camera discovery.
pub mod function {
    pub use crate::abi::{
        MEDIA_ENT_F_CAM_SENSOR as SENSOR, MEDIA_ENT_F_FLASH as FLASH, MEDIA_ENT_F_IO_V4L as VIDEO_IO,
        MEDIA_ENT_F_LENS as LENS,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub driver: String,
    pub model: String,
    pub bus_info: String,
    /// Media API version as `major << 16 | minor << 8 | patch`.
    pub media_version: u32,
}

/// One pad, addressed the way every link and subdevice ioctl wants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PadId {
    pub entity: u32,
    pub index: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pad {
    pub id: PadId,
    pub is_source: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entity {
    pub id: u32,
    pub name: String,
    /// `MEDIA_ENT_F_*`, see [`function`].
    pub function: u32,
    /// Major and minor number of the entity's V4L2 device node.
    pub devnode: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub source: PadId,
    pub sink: PadId,
    flags: u32,
}

impl Link {
    pub fn enabled(&self) -> bool {
        self.flags & abi::MEDIA_LNK_FL_ENABLED != 0
    }

    /// The driver fixed this link's state. It cannot be changed.
    pub fn immutable(&self) -> bool {
        self.flags & abi::MEDIA_LNK_FL_IMMUTABLE != 0
    }
}

/// A checked media graph: every link endpoint and pad refers to a listed entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTopology {
    pub version: u64,
    pub entities: Vec<Entity>,
    pub pads: Vec<Pad>,
    pub links: Vec<Link>,
    /// Pairs of entity ids that belong together, such as a sensor and its lens motor.
    pub ancillary: Vec<(u32, u32)>,
}

/// The arrays exactly as `MEDIA_IOC_G_TOPOLOGY` returned them.
///
/// `Display` and `FromStr` convert to a text form, so a graph recorded on one
/// device with `parfocal-ctl dump-graph --raw` can be parsed in a test elsewhere.
#[derive(Clone, Default)]
pub struct RawTopology {
    version: u64,
    entities: Vec<abi::media_v2_entity>,
    interfaces: Vec<abi::media_v2_interface>,
    pads: Vec<abi::media_v2_pad>,
    links: Vec<abi::media_v2_link>,
}

impl RawTopology {
    pub fn parse(&self) -> Result<MediaTopology> {
        const OP: &str = "media topology";
        let mut entities: Vec<Entity> = self
            .entities
            .iter()
            .map(|e| Entity { id: e.id, name: text(&{ e.name }), function: e.function, devnode: None })
            .collect();

        let mut pads = Vec::with_capacity(self.pads.len());
        for p in &self.pads {
            if !entities.iter().any(|e| e.id == p.entity_id) {
                return Err(Error::invalid(
                    OP,
                    format_args!("pad {} has unknown entity {}", { p.id }, { p.entity_id }),
                ));
            }
            let index = u16::try_from(p.index).map_err(|_| Error::invalid(OP, "pad index exceeds 16 bits"))?;
            let id = PadId { entity: p.entity_id, index };
            pads.push(Pad { id, is_source: p.flags & abi::MEDIA_PAD_FL_SOURCE != 0 });
        }
        let pad = |id: u32| {
            let i = self.pads.iter().position(|p| p.id == id);
            i.map(|i| pads[i].id).ok_or_else(|| Error::invalid(OP, format_args!("link to unknown pad {id}")))
        };

        let (mut links, mut ancillary) = (vec![], vec![]);
        for l in &self.links {
            match l.flags & abi::MEDIA_LNK_FL_LINK_TYPE {
                abi::MEDIA_LNK_FL_DATA_LINK => {
                    links.push(Link { source: pad(l.source_id)?, sink: pad(l.sink_id)?, flags: l.flags });
                }
                abi::MEDIA_LNK_FL_INTERFACE_LINK => {
                    // DVB and ALSA interfaces also appear here. They are not ours.
                    let interface = self.interfaces.iter().find(|i| {
                        i.id == l.source_id
                            && matches!(i.intf_type, abi::MEDIA_INTF_T_V4L_VIDEO | abi::MEDIA_INTF_T_V4L_SUBDEV)
                    });
                    let entity = entities.iter_mut().find(|e| e.id == l.sink_id);
                    if let (Some(i), Some(e)) = (interface, entity) {
                        // SAFETY: V4L interfaces always carry a device node, and both
                        // union members are plain integers.
                        let node = unsafe { i.__bindgen_anon_1.devnode };
                        e.devnode = Some((node.major, node.minor));
                    }
                }
                abi::MEDIA_LNK_FL_ANCILLARY_LINK => {
                    if ![l.source_id, l.sink_id].iter().all(|id| entities.iter().any(|e| e.id == *id)) {
                        return Err(Error::invalid(OP, "ancillary link to an unknown entity"));
                    }
                    ancillary.push((l.source_id, l.sink_id));
                }
                _ => {} // A link type newer than this code.
            }
        }
        Ok(MediaTopology { version: self.version, entities, pads, links, ancillary })
    }
}

impl fmt::Display for RawTopology {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "topology {}", self.version)?;
        for e in &self.entities {
            writeln!(f, "entity {} {:#x} {:#x} {}", { e.id }, { e.function }, { e.flags }, text(&{ e.name }))?;
        }
        for i in &self.interfaces {
            // SAFETY: plain integers in the first bytes of the union, which the kernel fills in.
            let node = unsafe { i.__bindgen_anon_1.devnode };
            writeln!(f, "interface {} {:#x} {} {}", { i.id }, { i.intf_type }, { node.major }, { node.minor })?;
        }
        for p in &self.pads {
            writeln!(f, "pad {} {} {:#x} {}", { p.id }, { p.entity_id }, { p.flags }, { p.index })?;
        }
        for l in &self.links {
            writeln!(f, "link {} {} {} {:#x}", { l.id }, { l.source_id }, { l.sink_id }, { l.flags })?;
        }
        Ok(())
    }
}

impl FromStr for RawTopology {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let mut raw = Self::default();
        for line in s.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let bad = || Error::invalid("recorded topology", format_args!("cannot read line {line:?}"));
            let mut fields = line.splitn(5, ' ');
            let kind = fields.next().ok_or_else(bad)?;
            let rest: Vec<&str> = fields.collect();
            let number = |i: usize| -> Result<u32> {
                let field: &str = rest.get(i).ok_or_else(bad)?;
                match field.strip_prefix("0x") {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => field.parse(),
                }
                .map_err(|_| bad())
            };
            match kind {
                "topology" => raw.version = number(0)?.into(),
                "entity" => {
                    let mut e = abi::media_v2_entity { id: number(0)?, function: number(1)?, ..Default::default() };
                    e.flags = number(2)?;
                    let name = rest.get(3).ok_or_else(bad)?;
                    if name.len() >= e.name.len() {
                        return Err(bad());
                    }
                    e.name.iter_mut().zip(name.bytes()).for_each(|(to, from)| *to = from as _);
                    raw.entities.push(e);
                }
                "interface" => {
                    let mut i = abi::media_v2_interface { id: number(0)?, intf_type: number(1)?, ..Default::default() };
                    i.__bindgen_anon_1.devnode = abi::media_v2_intf_devnode { major: number(2)?, minor: number(3)? };
                    raw.interfaces.push(i);
                }
                "pad" => raw.pads.push(abi::media_v2_pad {
                    id: number(0)?,
                    entity_id: number(1)?,
                    flags: number(2)?,
                    index: number(3)?,
                    ..Default::default()
                }),
                "link" => raw.links.push(abi::media_v2_link {
                    id: number(0)?,
                    source_id: number(1)?,
                    sink_id: number(2)?,
                    flags: number(3)?,
                    ..Default::default()
                }),
                _ => return Err(bad()),
            }
        }
        Ok(raw)
    }
}

/// An open `/dev/mediaN`.
#[derive(Debug)]
pub struct MediaDevice(File);

impl MediaDevice {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self(open_rw(path)?))
    }

    /// Reserve the device until this value is dropped. Fails with `EAGAIN` or `EACCES`
    /// while another program holds it. libcamera takes the same lock, so the two
    /// never reconfigure one device at the same time.
    pub fn lock(&self) -> Result<()> {
        // An open file description lock, unlike lockf(), survives when this process
        // opens and closes the device a second time.
        // SAFETY: all fields of `flock` are integers.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        // SAFETY: `lock` is initialised and outlives the call.
        if unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_OFD_SETLK, &lock) } < 0 {
            return Err(Error { op: "lock media device".into(), source: std::io::Error::last_os_error() });
        }
        Ok(())
    }

    pub fn info(&self) -> Result<DeviceInfo> {
        let mut i = abi::media_device_info::default();
        // SAFETY: the request takes a media_device_info, which holds no pointers.
        unsafe { ioctl!(&self.0, IO_MEDIA_IOC_DEVICE_INFO, &mut i)? };
        Ok(DeviceInfo {
            driver: text(&i.driver),
            model: text(&i.model),
            bus_info: text(&i.bus_info),
            media_version: i.media_version,
        })
    }

    pub fn topology(&self) -> Result<MediaTopology> {
        self.raw_topology()?.parse()
    }

    pub fn raw_topology(&self) -> Result<RawTopology> {
        const OP: &str = "MEDIA_IOC_G_TOPOLOGY";
        // Older kernels leave media_v2_pad.index at zero without an error.
        if self.info()?.media_version < (4 << 16) | (19 << 8) {
            return Err(Error::invalid(OP, "pad indices need Linux 4.19 or newer"));
        }
        // The first call returns the counts, the second fills the arrays. Sensors
        // that probe in between change both, so try again.
        for _ in 0..8 {
            let mut t = abi::media_v2_topology::default();
            // SAFETY: with null array pointers the kernel only writes the counts.
            unsafe { ioctl!(&self.0, IO_MEDIA_IOC_G_TOPOLOGY, &mut t)? };
            let mut raw = RawTopology {
                version: t.topology_version,
                entities: vec![Default::default(); t.num_entities as usize],
                interfaces: vec![Default::default(); t.num_interfaces as usize],
                pads: vec![Default::default(); t.num_pads as usize],
                links: vec![Default::default(); t.num_links as usize],
            };
            t.ptr_entities = raw.entities.as_mut_ptr() as u64;
            t.ptr_interfaces = raw.interfaces.as_mut_ptr() as u64;
            t.ptr_pads = raw.pads.as_mut_ptr() as u64;
            t.ptr_links = raw.links.as_mut_ptr() as u64;
            // SAFETY: each pointer refers to a live array with the length given in
            // its count. The kernel returns ENOSPC instead of writing past it.
            match unsafe { ioctl!(&self.0, IO_MEDIA_IOC_G_TOPOLOGY, &mut t) } {
                Ok(()) if t.topology_version == raw.version => return Ok(raw),
                Ok(()) => {}
                Err(e) if e.errno() == Some(libc::ENOSPC) => {}
                Err(e) => return Err(e),
            }
        }
        Err(Error::invalid(OP, "the graph kept changing while it was read"))
    }

    /// Enable or disable one link. The driver refuses this while the link streams.
    pub fn setup_link(&self, link: &Link, enable: bool) -> Result<()> {
        let mut d = abi::media_link_desc::default();
        (d.source.entity, d.source.index) = (link.source.entity, link.source.index);
        (d.sink.entity, d.sink.index) = (link.sink.entity, link.sink.index);
        d.source.flags = abi::MEDIA_PAD_FL_SOURCE;
        d.sink.flags = abi::MEDIA_PAD_FL_SINK;
        // The kernel rejects a change to any flag except ENABLED.
        d.flags = link.flags & !abi::MEDIA_LNK_FL_ENABLED;
        if enable {
            d.flags |= abi::MEDIA_LNK_FL_ENABLED;
        }
        // SAFETY: the request takes a media_link_desc, which holds no pointers.
        unsafe { ioctl!(&self.0, IO_MEDIA_IOC_SETUP_LINK, &mut d) }
    }

    /// Allocate a request. Drivers without the Request API answer `ENOTTY`.
    pub fn alloc_request(&self) -> Result<Request> {
        let mut fd = -1i32;
        // SAFETY: the request writes one int, a descriptor that we then own.
        unsafe {
            ioctl!(&self.0, IO_MEDIA_IOC_REQUEST_ALLOC, &mut fd)?;
            Ok(Request(own_fd("MEDIA_IOC_REQUEST_ALLOC", fd)?))
        }
    }
}

/// A set of controls and buffers the driver applies together to one frame.
///
/// Add controls with `Subdev::set_controls` or `VideoNode::set_controls`, add the
/// buffer with `BufferPool::queue`, then call [`Request::queue`]. The descriptor
/// polls `POLLPRI` on completion. After that, [`Request::reinit`] makes it reusable.
#[derive(Debug)]
pub struct Request(OwnedFd);

impl Request {
    pub fn queue(&self) -> Result<()> {
        // SAFETY: the request takes no argument.
        unsafe { ioctl!(&self.0, IO_MEDIA_REQUEST_IOC_QUEUE, std::ptr::null_mut::<()>()) }
    }

    pub fn reinit(&self) -> Result<()> {
        // SAFETY: the request takes no argument.
        unsafe { ioctl!(&self.0, IO_MEDIA_REQUEST_IOC_REINIT, std::ptr::null_mut::<()>()) }
    }

    pub(crate) fn raw(&self) -> i32 {
        self.0.as_raw_fd()
    }
}

impl AsFd for Request {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
