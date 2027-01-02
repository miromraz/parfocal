//! The client for a service that finds faces, see `docs/control-service.md`.

use crate::{
    service::{connect, unknown, Fields, Wire, STARTING, TIMEOUT},
    Part,
};
use parfocal_v4l2::{DmaBuf, Frame, PixelFormat, Rect};
use std::{io, path::Path};

const LARGEST: (u32, u32) = (320, 240);
const HEAD: usize = 52;
const ANSWER: usize = 688;
pub(crate) const FACES: usize = 10;
const RESULT: usize = 496;
/// 60 pictures a second. Every one of slow motion, read from uncached memory, keeps the processor too busy.
const APART_NS: i64 = 16_000_000;

pub(crate) struct Faces {
    pub message: Vec<u8>,
    pub found: Vec<Part>,
}

impl Faces {
    pub fn none() -> Self {
        Self::new(&[0; RESULT], vec![])
    }

    fn new(result: &[u8], found: Vec<Part>) -> Self {
        Self { message: [b"A3D3", result].concat(), found }
    }
}

pub(crate) struct FaceService {
    wire: Wire,
    readout: (u32, u32),
    pictures: Vec<DmaBuf>,
    format: PixelFormat,
    frame: u32,
    taken_ns: i64,
}

impl FaceService {
    pub fn connect(path: &Path, readout: (u32, u32), pictures: &[DmaBuf], format: PixelFormat) -> io::Result<Self> {
        let pictures = pictures.iter().map(DmaBuf::try_clone).collect::<Result<_, _>>().map_err(io::Error::other)?;
        let wire = Wire::new(connect(path)?)?;
        // There is no greeting, so the first answer has to wait for its libraries.
        wire.patience(STARTING)?;
        Ok(Self { wire, readout, pictures, format, frame: 0, taken_ns: 0 })
    }

    pub fn busy(&self) -> bool {
        self.wire.waiting > 0
    }

    pub fn wants(&self, frame: &Frame) -> bool {
        !self.busy() && (frame.timestamp_ns - self.taken_ns).abs() > APART_NS
    }

    /// `shown` is the part of the readout in the picture. The caller still has the frame's buffer.
    pub fn submit(&mut self, frame: &Frame, shown: Rect) -> io::Result<()> {
        let picture = self.pictures.get(frame.index as usize).ok_or_else(|| unknown("picture"))?;
        // SAFETY: the frame is finished, and it only goes back to the driver after this call.
        let picture = unsafe { picture.map() }.map_err(io::Error::other)?;
        let request = request(frame.sequence, &picture, self.format, self.readout, shown);
        (self.frame, self.taken_ns) = (frame.sequence, frame.timestamp_ns);
        self.wire.send(request, ANSWER);
        Ok(())
    }

    pub fn receive(&mut self) -> io::Result<Option<Faces>> {
        let Some(answer) = self.wire.receive()? else { return Ok(None) };
        self.wire.patience(TIMEOUT)?;
        if &answer[..4] != b"A3D2" || Fields(&answer).long(4) != self.frame {
            return Err(unknown("answer"));
        }
        Ok(Some(faces(&answer, self.readout)))
    }
}

/// 320x240, or 320x180 of a wide picture, as in stock Android.
fn small(format: PixelFormat) -> (u32, u32) {
    (LARGEST.0, (LARGEST.0 * format.height / format.width / 4 * 4).min(LARGEST.1))
}

fn request(frame: u32, picture: &[u8], format: PixelFormat, readout: (u32, u32), shown: Rect) -> Vec<u8> {
    let size = small(format);
    let mut request = Vec::with_capacity(HEAD + (size.0 * size.1) as usize);
    request.extend(b"A3D1");
    request.extend([frame, size.0, size.1].map(u32::to_le_bytes).concat());
    // Stock Android does not know either how the phone is held. The service finds all four.
    request.extend((-1i32).to_le_bytes());
    request.extend([readout.0, readout.1].map(u32::to_le_bytes).concat());
    request.extend([shown.left, shown.top].map(i32::to_le_bytes).concat());
    request.extend([shown.width, shown.height, readout.0, readout.1].map(u32::to_le_bytes).concat());
    shrink(picture, format, size, &mut request);
    request
}

/// The areas are those of our libcamera fork, with which the service was tested.
fn shrink(picture: &[u8], format: PixelFormat, (columns, rows): (u32, u32), out: &mut Vec<u8>) {
    let (width, stride) = (format.width as usize, format.stride as usize);
    let edge = |i: u32, all: u32, count: u32| (i * all / count) as usize;
    let step = (format.height / rows / 4).max(1) as usize;
    let mut sums = vec![0u16; width];
    for row in 0..rows {
        sums.fill(0);
        let mut lines = 0;
        for line in (edge(row, format.height, rows)..edge(row + 1, format.height, rows)).step_by(step) {
            let line = &picture[line * stride..][..width];
            sums.iter_mut().zip(line).for_each(|(sum, v)| *sum += u16::from(*v));
            lines += 1;
        }
        for column in 0..columns {
            let part = &sums[edge(column, format.width, columns)..edge(column + 1, format.width, columns)];
            let (sum, count) = (part.iter().map(|v| u32::from(*v)).sum::<u32>(), lines * part.len() as u32);
            out.push(((sum + count / 2) / count) as u8);
        }
    }
}

/// The other services end on a list that they cannot take, so such a one counts as no faces.
fn faces(answer: &[u8], readout: (u32, u32)) -> Faces {
    let fields = Fields(answer);
    let result = &answer[16..16 + RESULT];
    let count = fields.long(16 + 8) as usize;
    let published = fields.long(16 + RESULT) as usize;
    let number = |list: usize, face: usize, field: usize| fields.long(28 + 240 * list + 24 * face + 4 * field);
    let known = count <= FACES
        && published <= FACES
        && (0..2 * count).all(|i| (2..6).all(|field| number(i / count, i % count, field) <= 16384));
    if !known {
        return Faces::none();
    }
    // What stock Android tells apps: left, top, right and bottom.
    let found = (0..published).filter_map(|i| {
        let side = |start: usize, all: u32| {
            let at = |i| (f64::from(fields.long(i) as i32) / f64::from(all)).clamp(0.0, 1.0);
            let (from, to) = (at(start), at(start + 8));
            (to > from).then_some((from, to - from))
        };
        let at = 20 + RESULT + 16 * i;
        let ((left, width), (top, height)) = (side(at, readout.0)?, side(at + 4, readout.1)?);
        Some([left, top, width, height])
    });
    Faces::new(result, found.collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::service::tests::serve;
    use parfocal_softisp::{output_format, NV12};
    use std::{
        io::{Read, Write},
        thread,
        time::{Duration, Instant},
    };

    pub fn answer(frame: u32, faces: &[[u32; 4]]) -> Vec<u8> {
        let list = |faces: &[[u32; 4]]| {
            let mut list: Vec<u8> = (1..)
                .zip(faces)
                .flat_map(|(id, [x, y, w, h])| [id, 900, *x, *y, *w, *h])
                .flat_map(u32::to_le_bytes)
                .collect();
            list.resize(24 * FACES, 0);
            list
        };
        let mut data = b"A3D2".to_vec();
        data.extend([frame, 0, 5000].map(u32::to_le_bytes).concat());
        data.extend([frame, 0, faces.len() as u32].map(u32::to_le_bytes).concat());
        data.extend([list(faces), list(faces), vec![0; 4]].concat());
        data.extend((faces.len() as u32).to_le_bytes());
        data.extend(faces.iter().flat_map(|[x, y, w, h]| [*x, *y, x + w, y + h]).flat_map(u32::to_le_bytes));
        data.resize(ANSWER, 0);
        data
    }

    impl FaceService {
        pub fn ask(&mut self, frame: u32) {
            let whole = Rect { left: 0, top: 0, width: self.readout.0, height: self.readout.1 };
            let picture = vec![0; self.format.size as usize];
            self.frame = frame;
            self.wire.send(request(frame, &picture, self.format, self.readout, whole), ANSWER);
        }
    }

    fn wait(service: &mut FaceService) -> io::Result<Faces> {
        let begin = Instant::now();
        loop {
            if let Some(faces) = service.receive()? {
                return Ok(faces);
            }
            assert!(begin.elapsed() < Duration::from_secs(5), "no answer");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_request_has_the_layout_of_the_service() {
        let format = output_format(1920, 1088, NV12).unwrap();
        let mut picture = vec![50; format.size as usize];
        for line in picture.chunks_exact_mut(format.stride as usize) {
            line[960..1920].fill(150);
            line[1920..].fill(255);
        }
        let shown = Rect { left: 0, top: 424, width: 4624, height: 2620 };
        let request = request(7, &picture, format, (4624, 3468), shown);
        assert_eq!(request.len(), HEAD + 320 * 180);
        let long = |i: usize| Fields(&request).long(4 * i) as i32;
        assert_eq!((&request[..4], [1, 2, 3, 4].map(long)), (&b"A3D1"[..], [7, 320, 180, -1]));
        assert_eq!([5, 6, 7, 8, 9, 10, 11, 12].map(long), [4624, 3468, 0, 424, 4624, 2620, 4624, 3468]);
        for row in request[HEAD..].chunks_exact(320) {
            assert!(row[..160].iter().all(|v| *v == 50) && row[160..].iter().all(|v| *v == 150));
        }
    }

    #[test]
    fn small_copies_average_the_whole_picture() {
        for (w, h, rows) in
            [(1440, 1080, 240), (1920, 1088, 180), (640, 480, 240), (3840, 2176, 180), (2016, 1136, 180)]
        {
            let format = output_format(w, h, NV12).unwrap();
            assert_eq!(small(format), (320, rows));
            let line = |y: u32| vec![(y * 200 / h) as u8 + 20; format.stride as usize];
            let picture: Vec<u8> = (0..h).flat_map(line).collect();
            let mut out = vec![];
            shrink(&picture, format, (320, rows), &mut out);
            assert_eq!(out.len(), 320 * rows as usize);
            for (y, row) in out.chunks_exact(320).enumerate() {
                let want = (y as f64 + 0.5) * 200.0 / f64::from(rows) + 20.0;
                assert!(
                    row.iter().all(|v| (f64::from(*v) - want).abs() <= 1.5),
                    "{w}x{h} row {y}: {} for {want}",
                    row[0]
                );
            }
        }
    }

    #[test]
    fn faces_come_back_and_a_broken_service_ends() {
        let (path, server) = serve("faces", |mut client| {
            for (frame, faces) in [(3, &[[462, 347, 924, 867]][..]), (4, &[]), (5, &[[0, 0, 20000, 9]]), (6, &[])] {
                let mut request = vec![0; HEAD + 320 * 240];
                client.read_exact(&mut request).unwrap();
                assert_eq!(Fields(&request).long(4), frame);
                client.write_all(&answer(if frame == 6 { 9 } else { frame }, faces)).unwrap();
            }
        });
        let format = output_format(640, 480, NV12).unwrap();
        let mut service = FaceService::connect(&path, (4624, 3468), &[], format).unwrap();
        let mut ask = |frame| {
            service.ask(frame);
            assert!(service.busy());
            wait(&mut service)
        };
        let one = ask(3).unwrap();
        assert_eq!((one.message.len(), &one.message[..4]), (500, &b"A3D3"[..]));
        assert_eq!(
            [12, 16, 20, 24, 28, 32, 36].map(|at| Fields(&one.message).long(at)),
            [1, 1, 900, 462, 347, 924, 867]
        );
        assert_eq!(one.found.len(), 1);
        assert!(one.found[0].iter().zip([0.1, 0.1, 0.2, 0.25]).all(|(got, want)| (got - want).abs() < 1e-3));
        let none = ask(4).unwrap();
        assert_eq!((none.found.len(), Fields(&none.message).long(12)), (0, 0));
        assert_eq!(ask(5).unwrap().message, Faces::none().message);
        assert!(ask(6).is_err());
        server.join().unwrap();
        assert!(ask(7).is_err(), "the service is gone");
    }
    #[test]
    fn slow_motion_gives_every_fourth_picture() {
        let (path, server) = serve("faces-rate", |_| {});
        let format = output_format(1280, 736, NV12).unwrap();
        let mut service = FaceService::connect(&path, (2016, 1136), &[], format).unwrap();
        for (fps, expected) in [(30, 1), (60, 1), (240, 4)] {
            let given = (0..40).filter(|&sequence| {
                let timestamp_ns = (1 << 40) + i64::from(sequence) * 1_000_000_000 / fps;
                let wanted = service.wants(&Frame { index: 0, sequence, timestamp_ns, bytes_used: 0, corrupt: false });
                if wanted {
                    service.taken_ns = timestamp_ns;
                }
                wanted
            });
            assert_eq!(given.count(), 40 / expected, "{fps}");
            service.taken_ns = 0;
        }
        server.join().unwrap();
    }

    #[test]
    fn a_halted_service_gets_one_picture_and_ends() {
        let (path, server) = serve("halted", |mut client| {
            let mut all = vec![];
            client.read_to_end(&mut all).unwrap();
            assert_eq!(all.len(), HEAD + 320 * 240);
        });
        let format = output_format(640, 480, NV12).unwrap();
        let mut service = FaceService::connect(&path, (4624, 3468), &[], format).unwrap();
        service.wire.patience(Duration::from_millis(50)).unwrap();
        service.ask(0);
        assert!(service.busy() && service.receive().unwrap().is_none());
        assert!(wait(&mut service).is_err());
        drop(service);
        server.join().unwrap();
    }
}
