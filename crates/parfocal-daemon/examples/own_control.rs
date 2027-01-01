//! Our own exposure and white balance behind the protocol of a control service, see
//! docs/control-service.md. A program that compares control services can then ask it, too.
//!
//! own_control DIRECTORY TUNING: makes the sockets DIRECTORY/CAMERA.sock and DIRECTORY/CAMERA-video.sock.

use parfocal_3a::{ControlLoop, SensorRange, Tuning};
use parfocal_pipeline::light_statistics;
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    thread,
};

struct Camera {
    name: &'static str,
    tuning: &'static str,
    readout: (u32, u32),
    range: SensorRange,
}

/// The cameras of the Galaxy A52 as their drivers describe them.
fn cameras() -> [Camera; 6] {
    let range = |height, line_ns, least, step, margin, blank, gain_code| SensorRange {
        height,
        line_ns,
        min_exposure_lines: least,
        exposure_step: step,
        exposure_margin: margin,
        vblank: (blank, 60_000 - height as i32),
        vblank_step: 1,
        gain_code,
        gain_step: 1,
        digital_gain: None,
        focus: None,
    };
    let main = (13_672.0 / 1.441_922_401, 4, 1, 4);
    let depth = range(1932, 16_539.7, 4, 4, 16, 72, (256, 33_129));
    let camera = |name, tuning, readout, range| Camera { name, tuning, readout, range };
    [
        camera("main", "samsung,s5kgw1p", (4624, 3468), range(3468, main.0, main.1, main.2, main.3, 44, (32, 1024))),
        camera("wide", "samsung,s5kgw1p", (4624, 2604), range(2604, main.0, main.1, main.2, main.3, 908, (32, 1024))),
        camera("uw", "samsung,s5k3l6xx", (4000, 3000), range(3000, 10_246.95, 2, 1, 10, 253, (32, 512))),
        camera("front", "sony,imx616", (3264, 2448), range(2448, 13_250.2, 16, 1, 48, 66, (112, 1008))),
        camera("macro", "galaxycore,gc5035-macro", (2576, 1932), depth),
        camera("depth", "galaxycore,gc5035", (2576, 1932), depth),
    ]
}

fn serve(mut client: UnixStream, camera: &Camera, tuning: &Tuning, records: bool) -> io::Result<()> {
    let (frame_ns, line_ns) = (1e9 / 30.0, camera.range.line_ns);
    let margin = f64::from(camera.range.exposure_margin) * line_ns;
    let longest = tuning.exposure.as_ref().and_then(|e| e.steps.last()).map_or(0.0, |s| f64::from(s.1) * 1e3 + margin);
    let slowest = if records { frame_ns } else { longest.max(1e9 / 15.0) };
    let mut control = ControlLoop::new(camera.range, Some(tuning), (frame_ns, slowest), None).unwrap();
    control.avoid_bands(50);
    let first = control.initial();
    control.accepted(first, 0.0);
    // Statistics come when the next frame starts.
    let late = |control: &ControlLoop, sequence| control.frame_ns(sequence) + 2e6;
    let answer = |control: &ControlLoop, sequence: u32, shows: u32| {
        let used = control.processing(shows);
        let ns = (f64::from(used.exposure.lines) * line_ns) as u64;
        let code = control.applied(shows).gain_code as u32;
        let frame_lines = (control.frame_ns(shows) / line_ns).round() as u32;
        let mut reply = b"A3R1".to_vec();
        for number in [0, sequence, shows, frame_lines, used.exposure.lines, code, 0] {
            reply.extend(number.to_le_bytes());
        }
        reply.extend(ns.to_le_bytes());
        let [r, g, b] = used.white_balance;
        for number in [used.exposure.gain, used.digital_gain, 1.0, r, g, b] {
            reply.extend(number.to_le_bytes());
        }
        reply.extend(0u32.to_le_bytes());
        reply.extend([0.0f32, 1.0].map(f32::to_le_bytes).concat());
        reply.extend(0u32.to_le_bytes());
        reply.extend(used.exposure.gain.to_le_bytes());
        reply
    };
    client.write_all(&[&b"A3H3"[..], &[0; 4], &3u32.to_le_bytes(), &answer(&control, 0, 0)].concat())?;
    let mut head = [0; 28];
    while client.read_exact(&mut head).is_ok() {
        let long = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().unwrap());
        let (sequence, size) = (long(4), long(24));
        let mut data = vec![0; size as usize];
        client.read_exact(&mut data)?;
        let stats = light_statistics(&data, sequence, camera.readout).ok_or(io::ErrorKind::InvalidData)?;
        control.measured(&stats, &control.processing(sequence));
        let since = late(&control, sequence);
        if let Some(settings) = control.frame_done(sequence, since) {
            control.accepted(settings, since);
        }
        client.write_all(&answer(&control, sequence, sequence + 3))?;
    }
    Ok(())
}

fn main() {
    let mut arguments = std::env::args().skip(1).map(PathBuf::from);
    let (directory, data) = (arguments.next().unwrap(), arguments.next().unwrap());
    let listen = |camera: Camera, records: bool| {
        let file = data.join(format!("{}.toml", camera.tuning));
        let mut tuning = Tuning::parse(&fs::read_to_string(file).unwrap()).unwrap();
        tuning.exposure = tuning.video_exposure.take().filter(|_| records).or(tuning.exposure);
        let path = directory.join(format!("{}{}.sock", camera.name, if records { "-video" } else { "" }));
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(Path::new(&path)).unwrap();
        thread::spawn(move || {
            for client in listener.incoming() {
                let _ = serve(client.unwrap(), &camera, &tuning, records);
            }
        })
    };
    let all: Vec<_> =
        cameras().into_iter().zip(cameras()).flat_map(|(a, b)| [listen(a, false), listen(b, true)]).collect();
    all.into_iter().for_each(|t| t.join().unwrap());
}
