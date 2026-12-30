//! Runs on a phone with free cameras: `hardware --ignored --nocapture`. For photos,
//! PARFOCAL_TUNING is the directory with the manufacturer's tuning.

use parfocal_discovery::{MediaGraph, Roots};
use parfocal_pipeline::{
    camss::{CamssBackend, CamssDevice},
    developer::{Developer, Kind},
    Error, FrameControls, HardwareIspBackend, IspSettings, PipelineBackend, StreamUse,
};
use parfocal_v4l2::{DmaBuf, Link, MediaDevice, PixelFormat, Rect};
use std::{
    fs,
    path::{Path, PathBuf},
    thread::sleep,
    time::{Duration, Instant},
};

const FRAMES: u32 = 45;

fn enabled(media: &MediaDevice) -> Vec<Link> {
    media.topology().unwrap().links.into_iter().filter(Link::enabled).collect()
}

fn camss() -> (PathBuf, MediaDevice, MediaGraph) {
    let roots = Roots::default();
    roots
        .nodes("media")
        .unwrap()
        .into_iter()
        .find_map(|path| {
            let media = MediaDevice::open(&path).ok()?;
            let graph = MediaGraph::read(&roots, &path, &media).ok()?;
            (graph.bridge.info.driver == "qcom-camss").then_some((path, media, graph))
        })
        .expect("no CAMSS device")
}

/// Starts every camera that can run next to the others, checks that no frame is lost,
/// and that everything is back as before afterwards. Then the rest get their turn.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS"]
fn cameras_stream_at_the_same_time() {
    let (path, media, graph) = camss();
    let before = enabled(&media);
    let device = CamssDevice::open(&path).unwrap();
    assert!(matches!(CamssDevice::open(&path), Err(Error::Busy(_))), "a second owner got the device");

    let mut waiting = graph.cameras();
    while !waiting.is_empty() {
        println!();
        let mut running = vec![];
        let mut refused = vec![];
        for camera in waiting {
            let mut backend = CamssBackend::new(device.clone());
            assert!(backend.match_topology(&graph, &camera));
            match backend.configure_streams(&graph, &camera, StreamUse::Preview { min_size: (1280, 720) }) {
                Ok(config) => {
                    println!("{} {}x{}", camera.id, config.format.width, config.format.height);
                    let count = backend.allocate_dmabufs(4).unwrap().len() as u32;
                    for index in 0..count {
                        backend.queue_request(index, &FrameControls::default()).unwrap();
                    }
                    backend.start().unwrap();
                    running.push((camera, backend, vec![]));
                }
                Err(Error::Busy(why)) => {
                    println!("{} waits: {why}", camera.id);
                    refused.push(camera);
                }
                Err(e) => panic!("{}: {e}", camera.id),
            }
        }
        assert!(!running.is_empty());
        // About 30 frames per second. The limit only stops a hang.
        for _ in 0..800 {
            for (_, backend, frames) in &mut running {
                while let Some(frame) = backend.handle_frame_done().unwrap() {
                    backend.queue_request(frame.index, &FrameControls::default()).unwrap();
                    frames.push(frame);
                }
            }
            if running.iter().all(|r| r.2.len() as u32 >= FRAMES) {
                break;
            }
            sleep(Duration::from_millis(5));
        }
        for (camera, backend, frames) in &mut running {
            backend.teardown().unwrap();
            assert!(frames.len() as u32 >= FRAMES, "{}: only {} frames", camera.id, frames.len());
            assert!(frames.windows(2).all(|w| w[1].sequence == w[0].sequence + 1), "{}: lost frames", camera.id);
            assert!(frames.iter().all(|f| !f.corrupt), "{}: damaged frames", camera.id);
        }
        println!("{} cameras ran together", running.len());
        assert_eq!(enabled(&media), before, "links were not restored");
        waiting = refused;
    }
}

/// Raw frames come beside the pictures on every camera, each with the number of its picture,
/// and the pictures lose nothing. Also after a restart.
#[test]
#[ignore = "needs a phone with an extended Qualcomm CAMSS driver"]
fn raw_frames_beside_the_pictures() {
    let (path, _, graph) = camss();
    let device = CamssDevice::open(&path).unwrap();
    let mut backend = CamssBackend::new(device);
    backend.keep_raw(6);
    for camera in graph.cameras().iter().flat_map(|c| [c, c]) {
        let config = backend.configure_streams(&graph, camera, StreamUse::Processed { size: (1440, 1080) }).unwrap();
        let (width, height) = config.sensor.unwrap().size;
        let settings = IspSettings {
            black_level: [0.0625; 4],
            exposure_ns: 2e7,
            gain: 1.0,
            digital_gain: 1.0,
            white_balance: [1.0; 3],
            colour_matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            lens_shading: None,
            crop: Rect { left: 0, top: 0, width, height },
            meter: None,
        };
        for index in 0..backend.allocate_dmabufs(4).unwrap().len() as u32 {
            backend.queue_request(index, &FrameControls::default()).unwrap();
        }
        let format = backend.raw_frames().expect("no raw frames").0;
        assert_eq!((format.width, format.height), (width, height));
        backend.set_isp(&settings).unwrap();
        backend.start().unwrap();
        let (mut pictures, mut raws) = (vec![], vec![]);
        for _ in 0..600 {
            while let Some(frame) = backend.handle_frame_done().unwrap() {
                backend.set_isp(&settings).unwrap();
                while backend.take_statistics().unwrap().is_some() {}
                backend.queue_request(frame.index, &FrameControls::default()).unwrap();
                pictures.push(frame.sequence);
            }
            while let Some(frame) = backend.take_raw().unwrap() {
                backend.give_raw(frame.index).unwrap();
                raws.push(frame.sequence);
            }
            if pictures.len() as u32 >= FRAMES {
                break;
            }
            sleep(Duration::from_millis(5));
        }
        backend.teardown().unwrap();
        let gaps = |list: &[u32]| list.windows(2).filter(|w| w[1] != w[0] + 1).count();
        let (n, m) = (pictures.len(), raws.len());
        println!("{} {width}x{height}: {n} pictures, {m} raw frames, first {:?}", camera.id, raws.first());
        println!("  gaps: {} and {}", gaps(&pictures), gaps(&raws));
        assert!(n as u32 >= FRAMES && gaps(&pictures) == 0, "{pictures:?}");
        assert!(m + 6 >= n && gaps(&raws) == 0, "{raws:?}");
    }
}

/// The A52's cameras by the width of their photos, with the name of their tuning.
const TUNING: [(u32, &str); 4] =
    [(4624, "samsung,s5kgw1p"), (4000, "samsung,s5k3l6xx"), (3264, "sony,imx616"), (2576, "galaxycore,gc5035-macro")];
/// Parts of a picture in each direction.
const PARTS: usize = 24;

/// The mean of each part of a plane. The first `width` bytes of a line count.
fn brightness(buffer: &DmaBuf, format: &PixelFormat, width: usize) -> Vec<f64> {
    // SAFETY: nobody writes to the buffer any more.
    let data = unsafe { buffer.map().unwrap() };
    let (stride, height) = (format.stride as usize, format.height as usize);
    let mut sums = vec![(0u64, 0u64); PARTS * PARTS];
    for (y, line) in data.chunks(stride).take(height).enumerate().step_by(4) {
        for (x, value) in line[..width].iter().enumerate().filter(|(x, _)| x % 5 < 4) {
            let (sum, count) = &mut sums[y * PARTS / height * PARTS + x * PARTS / width];
            (*sum, *count) = (*sum + u64::from(*value), *count + 1);
        }
    }
    sums.iter().map(|(sum, count)| *sum as f64 / *count as f64).collect()
}

fn correlation(a: &[f64], b: &[f64]) -> f64 {
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let (ma, mb) = (mean(a), mean(b));
    let sum = |f: &dyn Fn(f64, f64) -> f64| a.iter().zip(b).map(|(x, y)| f(x - ma, y - mb)).sum::<f64>();
    sum(&|x, y| x * y) / (sum(&|x, _| x * x) * sum(&|_, y| y * y)).sqrt()
}

/// Photos from raw frames show the same as these.
#[test]
#[ignore = "needs a phone with the photo processors of Titan 170"]
fn photos_from_raw_frames() {
    let tuning = std::env::var("PARFOCAL_TUNING").expect("PARFOCAL_TUNING is not set");
    let (path, _, graph) = camss();
    let device = CamssDevice::open(&path).unwrap();
    for camera in graph.cameras() {
        let mut backend = CamssBackend::new(device.clone());
        let config = backend.configure_streams(&graph, &camera, StreamUse::Still { max_pixels: 16_100_000 }).unwrap();
        let format = config.format;
        let Some((_, name)) = TUNING.iter().find(|(width, _)| *width == format.width) else {
            println!("{}: no tuning for {} pixels", camera.id, format.width);
            continue;
        };
        let tree = fs::read(Path::new(&tuning).join(format!("{name}-photo.tree"))).unwrap();
        let (mut developer, pixels) = Developer::open(&tree, format).unwrap();

        let buffers: Vec<DmaBuf> =
            backend.allocate_dmabufs(4).unwrap().iter().map(|b| b.try_clone().unwrap()).collect();
        let state = backend.sensor_state().unwrap();
        let lines = state.exposure_lines.max;
        let controls = FrameControls { exposure_lines: Some(lines), ..Default::default() };
        for index in 0..buffers.len() as u32 {
            backend.queue_request(index, &controls).unwrap();
        }
        backend.start().unwrap();
        let mut frames = vec![];
        for _ in 0..400 {
            match backend.handle_frame_done().unwrap() {
                // The first ones have other settings.
                Some(frame) if frame.sequence < 6 => {
                    backend.queue_request(frame.index, &controls).unwrap();
                }
                Some(frame) => frames.push(frame),
                None => sleep(Duration::from_millis(5)),
            }
            if frames.len() == 3 {
                break;
            }
        }
        assert_eq!(frames.len(), 3, "{name}: no frames");
        let mode = config.sensor.unwrap();
        let settings = IspSettings {
            black_level: [0.0625; 4],
            exposure_ns: f64::from(lines) * mode.line_ns,
            gain: 1.0,
            digital_gain: 1.0,
            white_balance: [1.9, 1.0, 1.9],
            colour_matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            lens_shading: None,
            crop: Rect { left: 0, top: 0, width: mode.size.0, height: mode.size.1 },
            meter: None,
        };
        let raws: Vec<_> = frames.iter().map(|f| (&buffers[f.index as usize], settings)).collect();
        // The camera goes on in the meantime.
        let kinds = [Kind::Single];
        for kind in kinds {
            let start = Instant::now();
            let photo = developer.make(&raws, kind).unwrap();
            let ms = start.elapsed().as_millis();
            let raw = brightness(raws[2].0, &format, format.width as usize / 4 * 5);
            let shown = brightness(&photo, &pixels, pixels.width as usize);
            let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            // Lens shading and tones differ, so roughly. Upside down, it shows something else.
            let light: Vec<f64> = raw.iter().map(|v| (v - 16.0).max(0.0).sqrt()).collect();
            let turned: Vec<f64> = light.iter().rev().copied().collect();
            let (same, other) = (correlation(&light, &shown), correlation(&turned, &shown));
            println!(
                "{name} {kind:?}: {ms} ms, brightness {:.1} of {:.1}, alike {same:.3}, turned {other:.3}",
                mean(&shown),
                mean(&raw)
            );
            assert!(same > 0.6 && same > other + 0.2, "{name} {kind:?}: the photo shows something else");
        }
        backend.teardown().unwrap();
    }
}
