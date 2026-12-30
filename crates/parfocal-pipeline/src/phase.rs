//! Images from the focus pixels of a sensor. The sensor sends them beside the picture, on a
//! virtual channel of its own, and the VFE stores them through its second raw interface.

use crate::{Error, PhaseFrame, Result};
use parfocal_discovery::MediaGraph;
use parfocal_v4l2::{function, BufferPool, FourCc, Frame, Link, MbusFormat, Subdev, VideoNode, Which};
use std::{
    collections::HashSet,
    os::fd::{AsFd, BorrowedFd},
};

/// `MEDIA_BUS_FMT_Y10_1X10`
const Y10_1X10: u32 = 0x200a;
const Y10P: FourCc = FourCc(u32::from_le_bytes(*b"Y10P"));
const BUFFERS: u32 = 4;

pub(crate) struct Phase {
    pool: BufferPool,
    stride: usize,
    /// Images that nobody has asked for, oldest first.
    ready: Vec<Frame>,
}

/// The size of the phase image for a readout. Only the S5KGW1P's is known.
fn size(readout: (u32, u32)) -> Option<(u32, u32)> {
    match readout {
        (4624, 3468) => Some((472, 3456)),
        (4624, 2604) => Some((472, 2604)),
        _ => None,
    }
}

/// The way for phase images beside `route`, which goes through the pixel path.
pub(crate) fn links(graph: &MediaGraph, route: &[Link], busy: &HashSet<u32>) -> Option<Vec<Link>> {
    let name = |id: u32| graph.entities.get(&id).map(|e| e.name.as_str());
    let (csid, vfe) = route.iter().find_map(|l| {
        let vfe = name(l.sink.entity)?.strip_suffix("_pix")?;
        name(l.source.entity)?.starts_with("msm_csid").then_some((l.source.entity, vfe))
    })?;
    let wanted = format!("{vfe}_rdi1");
    let first = graph.outgoing(csid).find(|l| l.source.index == 2 && name(l.sink.entity) == Some(&wanted))?;
    let is_video = |l: &&Link| graph.entities.get(&l.sink.entity).is_some_and(|e| e.function == function::VIDEO_IO);
    let second = graph.outgoing(first.sink.entity).find(is_video)?;
    let free = [first, second].iter().all(|l| !busy.contains(&l.sink.entity));
    free.then(|| vec![*first, *second])
}

impl Phase {
    /// Call it after the formats of the route are set, because its receiver decides the
    /// channel.
    pub fn open(graph: &MediaGraph, links: &[Link], readout: (u32, u32)) -> Result<Self> {
        let refused = || Error::Unsupported("the driver refuses phase images".into());
        let node = |id: u32| graph.entities.get(&id).and_then(|e| e.devnode.as_deref()).ok_or_else(refused);
        let (width, height) = size(readout).ok_or_else(refused)?;
        let format = MbusFormat { width, height, code: Y10_1X10 };
        for pad in [links[0].source, links[0].sink] {
            if Subdev::open(node(pad.entity)?)?.set_format(pad.index, Which::Active, format)? != format {
                return Err(refused());
            }
        }
        let video = VideoNode::open(node(links[1].sink.entity)?)?;
        let got = video.set_format(width, height, Y10P)?;
        if (got.width, got.height, got.fourcc) != (width, height, Y10P) || got.stride < width / 4 * 5 {
            return Err(refused());
        }
        Ok(Self { pool: video.into_pool(BUFFERS)?, stride: got.stride as usize, ready: vec![] })
    }

    /// Call it before the pictures start.
    pub fn start(&mut self) -> Result<()> {
        (0..self.pool.buffers().len() as u32).try_for_each(|index| self.pool.queue(index, None))?;
        Ok(self.pool.start()?)
    }

    pub fn stop(&mut self) -> Result<()> {
        Ok(self.pool.stop()?)
    }

    pub fn poll_fd(&self) -> BorrowedFd<'_> {
        self.pool.as_fd()
    }

    /// Take finished images from the driver.
    pub fn advance(&mut self) -> Result<()> {
        while let Some(frame) = self.pool.dequeue()? {
            if frame.corrupt {
                self.pool.queue(frame.index, None)?;
            } else {
                self.ready.push(frame);
            }
            if self.ready.len() > 2 {
                self.pool.queue(self.ready.remove(0).index, None)?;
            }
        }
        Ok(())
    }

    /// The image of the frame with this number. The driver counts both alike. It takes the time
    /// of a phase image at the end of the frame and that of statistics at the start, so the
    /// nearest time would be that of the frame before.
    pub fn take(&mut self, sequence: u32) -> Result<Option<PhaseFrame>> {
        let Some(found) = self.ready.iter().position(|f| f.sequence == sequence) else { return Ok(None) };
        let frame = self.ready[found];
        // SAFETY: the driver gets the buffer back only after this.
        let data = unsafe { self.pool.buffers()[frame.index as usize].map()? }[..frame.bytes_used as usize].to_vec();
        for old in self.ready.drain(..=found) {
            self.pool.queue(old.index, None)?;
        }
        Ok(Some(PhaseFrame { stride: self.stride, data }))
    }
}
