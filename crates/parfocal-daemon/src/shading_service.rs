//! The client for a service that corrects the lens shading. How much a lens darkens each colour
//! depends on the light, so the edges would get a tint. See `docs/control-service.md`.

use crate::{
    focus_service::block,
    service::{connect, unknown, Fields, Wire},
};
use parfocal_pipeline::ShadingMesh;
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

/// Points of the mesh for each colour, and values for all of them.
const MESH: [u32; 2] = [17, 13];
const GAINS: usize = 4 * 17 * 13;
/// Cells in which the brightness is measured. The message has room for more of them.
const CELLS: [u32; 2] = [32, 24];
const CELL: usize = 24;
const ROOM: usize = 3072 * CELL;
/// Full scale of the measurements.
const BITS: u32 = 14;
const WHITE: u32 = (1 << BITS) - 1;

/// The brightness of the cells in a frame.
#[derive(Clone)]
pub(crate) struct Cells(Arc<[u8]>);

impl Cells {
    /// From the driver's statistics.
    pub fn of(statistics: &[u8]) -> Option<Self> {
        // The driver adds what it made of each cell.
        let cells = block(statistics, 0x8005)?.get(48..).filter(|c| c.len() == (CELLS[0] * CELLS[1]) as usize * 48)?;
        Some(Self(cells.chunks_exact(48).flat_map(|cell| &cell[..CELL]).copied().collect()))
    }
}

/// What it takes to correct the lens shading of one photo.
#[derive(Clone)]
pub(crate) struct PhotoShading {
    path: Arc<Path>,
    readout: [u32; 2],
    light: (f32, f32),
    cells: Cells,
    /// The photos of a session share a connection. It saves most of the time, and the service takes only four.
    wire: Arc<Mutex<Option<Wire>>>,
}

impl PhotoShading {
    /// The same for a photo with all lines of the sensor. The stream can lack some at the top and
    /// bottom. Its outer cells stand for those.
    pub fn whole(mut self, lines: u32) -> Self {
        let [_, height] = self.readout;
        let row = |i: u32| {
            let middle = (2 * i + 1) * lines / (2 * CELLS[1]);
            let there = middle.saturating_sub((lines - height) / 2) * CELLS[1] / height;
            let size = CELLS[0] as usize * CELL;
            &self.cells.0[there.min(CELLS[1] - 1) as usize * size..][..size]
        };
        self.cells = Cells((0..CELLS[1]).flat_map(row).copied().collect());
        self.readout[1] = lines;
        self
    }

    /// Wait for the corrected gains. Photos have a mesh of their own, and do not depend on the
    /// frames before.
    pub fn correct(&self, lux: f32, mesh: &ShadingMesh) -> io::Result<Vec<f32>> {
        let request = request(self.readout, darkest(lux, self.light), &self.cells, mesh, false);
        let mut kept = self.wire.lock().unwrap_or_else(PoisonError::into_inner);
        let ask = |mut wire: Wire| wire.ask(request.clone(), 4 + 4 * GAINS).map(|answer| (wire, answer));
        // The service can have ended since the last photo.
        let again = kept.take().and_then(|wire| ask(wire).ok());
        let (wire, answer) = again.map_or_else(|| ask(open(&self.path)?), Ok)?;
        let gains = gains(&answer)?;
        *kept = Some(wire);
        Ok(gains)
    }
}

/// A session with a service for lens shading.
pub(crate) struct ShadingService {
    wire: Wire,
    path: Arc<Path>,
    /// See `PhotoShading`.
    photos: Arc<Mutex<Option<Wire>>>,
    readout: [u32; 2],
    /// See `shading_light` in the tuning.
    light: (f32, f32),
    /// The frame that it works on.
    frame: u32,
}

impl ShadingService {
    pub fn connect(path: &Path, readout: (u32, u32), light: (f32, f32)) -> io::Result<Self> {
        Ok(Self {
            wire: open(path)?,
            path: path.into(),
            photos: Arc::default(),
            readout: readout.into(),
            light,
            frame: 0,
        })
    }

    /// For a photo of the scene in `cells`.
    pub fn photo(&self, cells: &Cells) -> PhotoShading {
        PhotoShading {
            path: self.path.clone(),
            readout: self.readout,
            light: self.light,
            cells: cells.clone(),
            wire: self.photos.clone(),
        }
    }

    /// The service still works on an earlier frame, so this one would be late.
    pub fn busy(&self) -> bool {
        self.wire.waiting > 0
    }

    /// Correct `mesh`, which the tuning has for this light, with what a frame shows.
    pub fn submit(&mut self, frame: u32, lux: f32, cells: &Cells, mesh: &ShadingMesh) {
        self.frame = frame;
        self.wire.send(request(self.readout, darkest(lux, self.light), cells, mesh, true), 4 + 4 * GAINS);
    }

    /// Corrected gains, and the frame that they come from.
    pub fn receive(&mut self) -> io::Result<Option<(u32, Vec<f32>)>> {
        self.wire.receive()?.map(|answer| Ok((self.frame, gains(&answer)?))).transpose()
    }
}

/// A new session of the service.
fn open(path: &Path) -> io::Result<Wire> {
    let mut wire = Wire::new(connect(path)?)?;
    wire.send(b"C\0\0\0\0".to_vec(), 0);
    Ok(wire)
}

fn gains(answer: &[u8]) -> io::Result<Vec<f32>> {
    let gains: Vec<f32> = answer[4..].chunks_exact(4).map(|v| f32::from_bits(Fields(v).long(0))).collect();
    if Fields(answer).long(0) != 0 || !gains.iter().all(|gain| (1.0..=8.0).contains(gain)) {
        return Err(unknown("lens shading"));
    }
    Ok(gains)
}

/// The lowest level that counts, from 1 in bright light to 4 in the dark.
fn darkest(lux: f32, (bright, dark): (f32, f32)) -> u8 {
    if lux <= bright {
        return 1;
    }
    let [lux, bright, dark] = [lux, bright, dark].map(f64::from);
    let share = ((lux - bright) / (dark - bright)).min(1.0) as f32;
    (1.0 + 3.0 * share + 0.5) as u8
}

/// `slowly`: change little from frame to frame.
fn request(readout: [u32; 2], darkest: u8, cells: &Cells, mesh: &ShadingMesh, slowly: bool) -> Vec<u8> {
    let longs = |values: &[u32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
    // Cells of whole pixel pairs.
    let cell = [0, 1].map(|i| (readout[i] / CELLS[i]) & !1);
    let mut out = b"P\0\0\0\0".to_vec();
    out.extend(longs(&[MESH, mesh.cell].concat()));
    out.extend(longs(&[mesh.cells]));
    out.extend(longs(&[mesh.outside, readout, cell, CELLS].concat()));
    out.extend(longs(&[0, WHITE - 1, WHITE - 1, WHITE - 1, WHITE - 1, BITS]));
    out.push(255);
    out.extend([darkest; 16]);
    out.extend([0, 3, 0]);
    out.extend([0.4f32, 1.0, 1.0].iter().flat_map(|v| v.to_le_bytes()));
    out.extend([slowly.into(), 0, 0, 0]);

    out.extend(longs(&[0, CELLS[0] * CELLS[1], BITS, WHITE, WHITE, WHITE, WHITE]));
    out.extend(&cells.0[..]);
    out.resize(out.len() + ROOM - cells.0.len(), 0);
    out.extend(mesh.gains.iter().flat_map(|v| v.to_le_bytes()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::serve;
    use parfocal_3a::Light;
    use parfocal_pipeline::{developer::Developer, IspSettings};
    use parfocal_v4l2::{BayerOrder, PixelFormat, Rect};
    use std::{
        env, fs,
        io::{Read, Write},
        thread,
        time::Duration,
    };

    const REQUEST: usize = 5 + 112 + 28 + ROOM + 4 * GAINS;

    fn statistics() -> Vec<u8> {
        let mut block = [0x8005, 48 + 768 * 48].map(u32::to_le_bytes).concat();
        block.resize(48, 0);
        block.extend((0..768u32).flat_map(|i| [[i; 6], [!0; 6]].concat()).flat_map(u32::to_le_bytes));
        [[1, block.len() as u32].map(u32::to_le_bytes).concat(), block].concat()
    }

    #[test]
    fn a_mesh_comes_back_corrected() {
        let answer = |status: u32, gain: f32| {
            [status.to_le_bytes().to_vec(), [gain; GAINS].iter().flat_map(|g| g.to_le_bytes()).collect()].concat()
        };
        let (path, server) = serve("shading", move |mut client| {
            let mut request = vec![0; 5];
            client.read_exact(&mut request).unwrap();
            assert_eq!(request, b"C\0\0\0\0");
            // The second answer is no lens shading.
            for (level, gain) in [(1, 1.5), (4, 0.5)] {
                let mut request = vec![0; REQUEST];
                client.read_exact(&mut request).unwrap();
                let long = |i: usize| Fields(&request[5..]).long(4 * i);
                assert_eq!((request[0], request[5 + 77]), (b"P"[0], level));
                assert_eq!(
                    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map(long),
                    [17, 13, 38, 38, 8, 120, 90, 4624, 3468, 144, 144]
                );
                // Behind the settings, the cells without what the driver added, then the mesh.
                assert_eq!(
                    [28 + 1, 28 + 7, 28 + 13, 28 + 7 + 6 * 767 + 5, 28 + 7 + 6 * 768].map(long),
                    [768, 0, 1, 767, 0]
                );
                assert_eq!(request[REQUEST - 4..], 2.0f32.to_le_bytes());
                client.write_all(&answer(0, gain)).unwrap();
            }
        });
        let mesh = ShadingMesh { cell: [38; 2], cells: 8, outside: [120, 90], gains: vec![2.0; GAINS] };
        let mut service = ShadingService::connect(&path, (4624, 3468), (200.0, 220.0)).unwrap();
        let cells = Cells::of(&statistics()).unwrap();
        let mut ask = |frame, lux| {
            service.submit(frame, lux, &cells, &mesh);
            while service.busy() {
                thread::sleep(Duration::from_millis(1));
                if let Some(answer) = service.receive()? {
                    return Ok(answer);
                }
            }
            Err(unknown("end"))
        };
        assert_eq!(ask(7, 150.0).unwrap(), (7, vec![1.5; GAINS]));
        assert_eq!(ask(8, 300.0).unwrap_err().kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();

        // A photo has its own connection, and nothing to do with the frames before.
        let (path, server) = serve("photo-shading", move |mut client| {
            client.read_exact(&mut [0; 5]).unwrap();
            for gain in [1.5, 1.25] {
                let mut request = vec![0; REQUEST];
                client.read_exact(&mut request).unwrap();
                assert_eq!((request[0], request[5 + 77]), (b"P"[0], 4));
                assert_eq!(request[5 + 108..][..4], [0; 4]);
                client.write_all(&answer(0, gain)).unwrap();
            }
        });
        let photo = PhotoShading { path: path.into(), ..service.photo(&cells) };
        // The second one shares the connection.
        assert_eq!(photo.correct(300.0, &mesh).unwrap(), vec![1.5; GAINS]);
        assert!(service.photo(&cells).wire.lock().unwrap().is_some());
        assert_eq!(photo.correct(300.0, &mesh).unwrap(), vec![1.25; GAINS]);
        server.join().unwrap();
        // The service has ended. The next photo starts it again.
        let (path, server) = serve("photo-shading-again", move |mut client| {
            client.read_exact(&mut vec![0; 5 + REQUEST]).unwrap();
            client.write_all(&answer(0, 1.75)).unwrap();
        });
        let photo = PhotoShading { path: path.into(), ..photo };
        assert_eq!(photo.correct(300.0, &mesh).unwrap(), vec![1.75; GAINS]);
        server.join().unwrap();
        assert_eq!([200.0, 203.3, 203.4, 215.0, 220.0].map(|lux| darkest(lux, (200.0, 220.0))), [1, 1, 2, 3, 4]);
        assert_eq!(darkest(150.0, (0.0, 0.0)), 4);
    }

    #[test]
    fn outer_cells_stand_for_missing_lines() {
        let row = CELLS[0] as usize * CELL;
        let photo = PhotoShading {
            path: Path::new("/").into(),
            readout: [4624, 2604],
            light: (0.0, 0.0),
            cells: Cells((0..24).flat_map(|i| vec![i; row]).collect()),
            wire: Arc::default(),
        };
        let rows = |photo: &PhotoShading| photo.cells.0.iter().step_by(row).copied().collect::<Vec<_>>();
        assert_eq!(rows(&photo.clone().whole(2604)), (0..24).collect::<Vec<_>>());
        let whole = photo.whole(3468);
        assert_eq!(whole.readout, [4624, 3468]);
        let want = [0, 0, 0, 0, 2, 3, 4, 6, 7, 8, 10, 11, 12, 13, 15, 16, 17, 19, 20, 21, 23, 23, 23, 23];
        assert_eq!(rows(&whole), want);
    }

    /// The gains that the original gave the hardware for photos, from the same light and cells.
    #[test]
    #[ignore = "needs a Galaxy A52 with the service, and recorded photos"]
    fn photos_as_recorded() {
        let root = env::var("PARFOCAL_SHADING").expect("PARFOCAL_SHADING has to name the recordings");
        let files = fs::read_dir(root).unwrap().map(|entry| entry.unwrap().path());
        let (mut wrong, wire) = (vec![], Arc::default());
        for file in files.filter(|path| path.extension().is_some_and(|e| e == "shade")) {
            let data = fs::read(&file).unwrap();
            let (fields, (cells, want)) = (Fields(&data), data[24..].split_at(768 * CELL));
            let [lux, temperature_k, bright, dark] = [0, 4, 16, 20].map(|i| fields.float(i));
            let (width, height) = (fields.long(8), fields.long(12));
            let stride = (width * 5 / 4).next_multiple_of(16);
            let tree = fs::read(file.with_extension("tree")).unwrap();
            // The driver knows each size with the order of its sensor only.
            let open = |order: BayerOrder| {
                let raw = PixelFormat { width, height, fourcc: order.packed(), stride, size: stride * height };
                Developer::open(&tree, None, raw)
            };
            let (developer, _) = open(BayerOrder::GRBG).or_else(|_| open(BayerOrder::RGGB)).unwrap();
            let settings = IspSettings {
                black_level: [0.0; 4],
                exposure_ns: 1e7,
                gain: 1.0,
                digital_gain: 1.0,
                white_balance: [1.0; 3],
                light: Some(Light {
                    gain: 1.0,
                    lux,
                    temperature_k,
                    contrast: 1.0,
                    matrix: None,
                    tones: None,
                    notes: None,
                    led: 0.0,
                }),
                colour_matrix: [[0.0; 3]; 3],
                lens_shading: None,
                shading_gains: None,
                crop: Rect { left: 0, top: 0, width, height },
                meter: None,
                focus: None,
            };
            let photo = PhotoShading {
                path: Path::new("/run/a52q-3a/tintless.sock").into(),
                readout: [width, height],
                light: (bright, dark),
                cells: Cells(cells.into()),
                wire: Arc::clone(&wire),
            };
            let gains = photo.correct(lux, &developer.shading_mesh(&settings).unwrap()).unwrap();
            let codes = gains.iter().map(|gain| (gain * 1024.0 + 0.5) as i64);
            let off = codes.zip(want.chunks_exact(4)).map(|(code, w)| code.abs_diff(Fields(w).long(0).into()));
            let off = off.max().unwrap();
            println!("{}: at most {off} of 1024 off", file.display());
            wrong.extend((off > 0).then_some(file));
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}
