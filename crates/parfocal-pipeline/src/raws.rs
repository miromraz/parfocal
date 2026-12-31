//! The sensor's raw frames beside the processed pictures, for photos while a stream runs. They
//! come through another output of the same VFE.

use crate::{Error, Result};
use parfocal_discovery::MediaGraph;
use parfocal_v4l2::{BayerOrder, BufferPool, DmaBuf, Frame, Link, MbusFormat, PixelFormat, Subdev, VideoNode, Which};
use std::{
    collections::VecDeque,
    os::fd::{AsFd, BorrowedFd},
};

/// How far the time between the first and the last line of a frame can be from the calculated
/// one. The next frame is 33 ms away.
const TOLERANCE_NS: i64 = 8_000_000;

pub(crate) struct Raws {
    pool: BufferPool,
    format: PixelFormat,
    order: BayerOrder,
    numbers: Numbers,
}

/// Links from the CSID behind `pixels`, its link to the pixel path, to the node for raw frames.
pub(crate) fn links(graph: &MediaGraph, pixels: &Link) -> Option<[Link; 2]> {
    let vfe = graph.entities.get(&pixels.sink.entity)?.name.strip_suffix("pix")?;
    // Source pad 3 of a CSID carries virtual channel 0 to the third RDI, also while PIX runs. On
    // the SM7150 that RDI makes the pixel path report an error with every frame. The first one,
    // on source pad 1 like the pixel path, does not.
    let (pad, rdi) = if super::camss::delivers_whole(graph) { (1, "rdi0") } else { (3, "rdi2") };
    let named = |l: &&Link| graph.entities.get(&l.sink.entity).is_some_and(|e| e.name == format!("{vfe}{rdi}"));
    let first = graph.outgoing(pixels.source.entity).filter(|l| l.source.index == pad).find(named)?;
    Some([*first, *graph.outgoing(first.sink.entity).next()?])
}

impl Raws {
    /// The links have to be enabled. `line_ns` is the time that the sensor takes for a line.
    pub fn open(graph: &MediaGraph, links: &[Link; 2], format: MbusFormat, line_ns: f64, count: u32) -> Result<Self> {
        let devnode = |id: u32| {
            let found = graph.entities.get(&id).and_then(|e| e.devnode.as_deref());
            found.ok_or_else(|| Error::Unsupported(format!("entity {id} has no device node")))
        };
        let [first, second] = links;
        for pad in [first.source, first.sink, second.source] {
            let got = Subdev::open(devnode(pad.entity)?)?.set_format(pad.index, Which::Active, format)?;
            if got != format {
                return Err(Error::Unsupported(format!("entity {} turns {format} into {got}", pad.entity)));
            }
        }
        let order = BayerOrder::from_mbus(format.code);
        let order = order.ok_or_else(|| Error::Unsupported(format!("{format} is no raw format")))?;
        let node = VideoNode::open(devnode(second.sink.entity)?)?;
        let pixels = node.set_format(format.width, format.height, order.packed())?;
        super::camss::check_layout(
            &pixels,
            (format.width, format.height),
            order.packed(),
            format.width.div_ceil(4) * 5,
            2,
        )?;
        let readout = (f64::from(format.height) * line_ns) as i64;
        Ok(Self { pool: node.into_pool(count)?, format: pixels, order, numbers: Numbers::new(readout) })
    }

    /// Before the pixel path starts, because that is what starts the sensor.
    pub fn start(&mut self) -> Result<()> {
        (0..self.pool.buffers().len() as u32).try_for_each(|index| self.pool.queue(index, None))?;
        Ok(self.pool.start()?)
    }

    pub fn frames(&self) -> (PixelFormat, BayerOrder, &[DmaBuf]) {
        (self.format, self.order, self.pool.buffers())
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.pool.as_fd()
    }

    /// A processed frame came.
    pub fn saw(&mut self, frame: &Frame) {
        self.numbers.saw(frame.sequence, frame.timestamp_ns);
    }

    /// The next raw frame, with the number and time of the picture that shows the same.
    pub fn take(&mut self) -> Result<Option<Frame>> {
        let whole = self.format.stride * self.format.height;
        while let Some(frame) = self.pool.dequeue()? {
            if frame.corrupt || frame.bytes_used < whole {
                self.pool.queue(frame.index, None)?;
            } else {
                self.numbers.waiting.push_back(frame);
            }
        }
        while let Some((frame, picture)) = self.numbers.next() {
            match picture {
                Some((sequence, timestamp_ns)) => return Ok(Some(Frame { sequence, timestamp_ns, ..frame })),
                None => self.pool.queue(frame.index, None)?,
            }
        }
        Ok(None)
    }

    pub fn give(&self, index: u32) -> Result<()> {
        Ok(self.pool.queue(index, None)?)
    }
}

/// The two outputs count on their own, and their times differ: pictures have that of their
/// first line, and raw frames the one when they were complete.
pub(crate) struct Numbers {
    readout_ns: i64,
    /// Number and time of the last pictures, oldest first.
    pictures: VecDeque<(u32, i64)>,
    pub waiting: VecDeque<Frame>,
}

impl Numbers {
    pub fn new(readout_ns: i64) -> Self {
        Self { readout_ns, pictures: VecDeque::new(), waiting: VecDeque::new() }
    }

    pub fn saw(&mut self, sequence: u32, start_ns: i64) {
        self.pictures.push_back((sequence, start_ns));
        if self.pictures.len() > 16 {
            self.pictures.pop_front();
        }
    }

    /// The oldest raw frame once its picture is known, with that one's number and time.
    /// Without them, the picture was lost.
    pub fn next(&mut self) -> Option<(Frame, Option<(u32, i64)>)> {
        let start = self.waiting.front()?.timestamp_ns - self.readout_ns;
        let found = self.pictures.iter().find(|p| (p.1 - start).abs() <= TOLERANCE_NS).copied();
        let passed = self.pictures.back().is_some_and(|p| p.1 > start + TOLERANCE_NS);
        if found.is_none() && !passed {
            return None;
        }
        self.waiting.pop_front().map(|frame| (frame, found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_frames_get_the_number_of_their_picture() {
        let raw =
            |index, ms: i64| Frame { index, sequence: 0, timestamp_ns: ms * 1_000_000, bytes_used: 1, corrupt: false };
        let mut n = Numbers::new(33_000_000);
        // The raw frame can come before its picture.
        n.waiting.push_back(raw(0, 133));
        assert_eq!(n.next(), None);
        n.saw(7, 100_000_000);
        assert_eq!(n.next().unwrap().1, Some((7, 100_000_000)));
        // Picture 8 was lost, and 9 shows that it will not come any more.
        n.waiting.extend([raw(1, 167), raw(2, 201)]);
        assert_eq!(n.next(), None);
        n.saw(9, 167_000_000);
        assert_eq!(n.next(), Some((raw(1, 167), None)));
        assert_eq!(n.next(), Some((raw(2, 201), Some((9, 167_000_000)))));
        assert_eq!(n.next(), None);
    }
}
