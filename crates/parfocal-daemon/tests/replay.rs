//! Plays a recorded session to a control service: `replay --ignored --nocapture`. The
//! recordings are not part of this repository. PARFOCAL_SERVICE is the socket,
//! PARFOCAL_RECORDING the file with the statistics of all frames, one after the other.
//! PARFOCAL_DECISIONS is a text file with what the manufacturer's software decided on each:
//! exposure in nanoseconds, gain, white balance, colour temperature, light index, settled.
//! PARFOCAL_FACES is a file with an `A3D3` message to send before each frame.

use parfocal_3a::{ControlLoop, SensorRange, Tuning};
use parfocal_daemon::ExposureService;
use std::{
    fs,
    path::Path,
    thread::sleep,
    time::{Duration, Instant},
};

const STATISTICS: usize = 302_216;
/// The Galaxy A52's main camera, 4624x3468.
const RANGE: SensorRange = SensorRange {
    height: 3468,
    line_ns: 13_672.0 / 1.441_922_401,
    min_exposure_lines: 1,
    exposure_step: 1,
    exposure_margin: 4,
    vblank: (32, 60_000),
    vblank_step: 1,
    gain_code: (32, 1024),
    gain_step: 1,
    digital_gain: Some((256, 4095)),
    focus: None,
};
/// Frames until the sensor shows new settings.
const DELAY: u32 = 2;

#[test]
#[ignore = "needs a recording and the service that decided on it"]
fn decisions_reach_the_sensor_as_recorded() {
    let path = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let recording = fs::read(path("PARFOCAL_RECORDING")).unwrap();
    let decisions = fs::read_to_string(path("PARFOCAL_DECISIONS")).unwrap();
    let tuning = Tuning::parse(include_str!("../../../data/tuning/samsung,s5kgw1p.toml")).unwrap();
    let mut service = ExposureService::connect(Path::new(&path("PARFOCAL_SERVICE")), false).unwrap();
    let mut control = ControlLoop::new(RANGE, Some(&tuning), (33.3e6, 100e6), None).unwrap();
    control.follow(service.first);
    // As in a stream, where the first answer comes after the first frame.
    control.frame_done(0, 0.0);
    let faces = std::env::var("PARFOCAL_FACES").ok().map(|file| fs::read(file).unwrap());
    let mut commands = vec![];
    for (sequence, (statistics, recorded)) in (0..).zip(recording.chunks(STATISTICS).zip(decisions.lines())) {
        let used = control.applied(sequence);
        faces.iter().for_each(|message| service.faces(message));
        service.submit(sequence, used.exposure_lines as u32, used.gain_code as u32, statistics).unwrap();
        let begin = Instant::now();
        let d = loop {
            if let Some(decision) = service.receive().unwrap() {
                break decision;
            }
            assert!(begin.elapsed() < Duration::from_secs(2), "no answer");
            sleep(Duration::from_millis(1));
        };
        let [r, g, b] = d.white_balance;
        let light = d.light;
        let got = [d.exposure_ns as f64, d.gain.into(), r.into(), g.into(), b.into()];
        let got: Vec<f64> = got.into_iter().chain([light.temperature_k.into(), light.lux.into()]).collect();
        // The recording has the full precision of its 32 bit numbers.
        let want: Vec<f64> = recorded.split_whitespace().map(|v| v.parse().unwrap()).collect();
        assert_eq!((&got[..], f64::from(u8::from(d.settled))), (&want[..7], want[7]), "frame {sequence}");
        assert_eq!(d.sequence, sequence);
        commands.push(d);
        control.follow(d);
        control.frame_done(sequence + d.frame - d.sequence - DELAY, 0.0);
        // Later frames are checked against this decision, the first that shows it included.
        let s = control.applied(d.frame);
        let sensor = [s.exposure_lines, s.gain_code, s.digital_gain.unwrap(), s.vblank + RANGE.height as i32];
        let asked = [d.exposure_lines, d.gain_code, d.digital_gain_code, d.frame_lines].map(|v| v as i32);
        assert_eq!(sensor, asked, "frame {sequence}");
    }
    let different = commands.windows(2).filter(|d| d[0].exposure_lines != d[1].exposure_lines).count();
    println!("{} frames as recorded, {different} changes of the exposure", commands.len());
    assert!(!commands.is_empty());
}
