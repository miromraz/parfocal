//! The client for a service that corrects the lens shading. How much a lens darkens each colour
//! depends on the light, so the edges would get a tint. See `docs/control-service.md`.

use crate::{
    focus_service::block,
    service::{connect, unknown, Fields, Wire},
};
use parfocal_pipeline::ShadingMesh;
use std::{io, path::Path};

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
pub(crate) struct Cells(Vec<u8>);

impl Cells {
    /// From the driver's statistics.
    pub fn of(statistics: &[u8]) -> Option<Self> {
        // The driver adds what it made of each cell.
        let cells = block(statistics, 0x8005)?.get(48..).filter(|c| c.len() == (CELLS[0] * CELLS[1]) as usize * 48)?;
        Some(Self(cells.chunks_exact(48).flat_map(|cell| &cell[..CELL]).copied().collect()))
    }
}

/// A session with a service for lens shading.
pub(crate) struct ShadingService {
    wire: Wire,
    readout: [u32; 2],
    /// See `shading_light` in the tuning.
    light: (f32, f32),
    /// The frame that it works on.
    frame: u32,
}

impl ShadingService {
    pub fn connect(path: &Path, readout: (u32, u32), light: (f32, f32)) -> io::Result<Self> {
        let mut wire = Wire::new(connect(path)?)?;
        wire.send(b"C\0\0\0\0".to_vec(), 0);
        Ok(Self { wire, readout: [readout.0, readout.1], light, frame: 0 })
    }

    /// The service still works on an earlier frame, so this one would be late.
    pub fn busy(&self) -> bool {
        self.wire.waiting > 0
    }

    /// Correct `mesh`, which the tuning has for this light, with what a frame shows.
    pub fn submit(&mut self, frame: u32, lux: f32, cells: &Cells, mesh: &ShadingMesh) {
        self.frame = frame;
        self.wire.send(request(self.readout, darkest(lux, self.light), cells, mesh), 4 + 4 * GAINS);
    }

    /// Corrected gains, and the frame that they come from.
    pub fn receive(&mut self) -> io::Result<Option<(u32, Vec<f32>)>> {
        let Some(answer) = self.wire.receive()? else { return Ok(None) };
        let gains: Vec<f32> = answer[4..].chunks_exact(4).map(|v| f32::from_bits(Fields(v).long(0))).collect();
        if Fields(&answer).long(0) != 0 || !gains.iter().all(|gain| (1.0..=8.0).contains(gain)) {
            return Err(unknown("lens shading"));
        }
        Ok(Some((self.frame, gains)))
    }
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

fn request(readout: [u32; 2], darkest: u8, cells: &Cells, mesh: &ShadingMesh) -> Vec<u8> {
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
    // Change slowly from frame to frame.
    out.extend([1, 0, 0, 0]);

    out.extend(longs(&[0, CELLS[0] * CELLS[1], BITS, WHITE, WHITE, WHITE, WHITE]));
    out.extend(&cells.0);
    out.resize(out.len() + ROOM - cells.0.len(), 0);
    out.extend(mesh.gains.iter().flat_map(|v| v.to_le_bytes()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::serve;
    use std::{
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
        assert_eq!([200.0, 203.3, 203.4, 215.0, 220.0].map(|lux| darkest(lux, (200.0, 220.0))), [1, 1, 2, 3, 4]);
        assert_eq!(darkest(150.0, (0.0, 0.0)), 4);
    }
}
