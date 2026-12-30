//! Runs on a phone with free cameras: `hardware --ignored --nocapture`. For photos,
//! PARFOCAL_TUNING is the directory with the manufacturer's tuning.

use parfocal_discovery::{Camera, MediaGraph, Roots};
use parfocal_pipeline::{
    camss::{sizes, CamssBackend, CamssDevice},
    choice::{Choice, Plan, Scene, Wish},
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
            shading_gains: None,
            crop: Rect { left: 0, top: 0, width, height },
            meter: None,
            light: None,
            focus: None,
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

/// The A52's cameras by the size of their photos, with the name of their tuning.
const TUNING: [((u32, u32), &str); 4] = [
    ((4624, 3468), "samsung,s5kgw1p"),
    ((4000, 3000), "samsung,s5k3l6xx"),
    ((3264, 2448), "sony,imx616"),
    ((2576, 1932), "galaxycore,gc5035-macro"),
];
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

/// How much neighbouring pixels differ in the smoothest tenth of the picture's parts, where
/// that is only noise.
fn noise(buffer: &DmaBuf, format: &PixelFormat) -> f64 {
    // SAFETY: as above.
    let data = unsafe { buffer.map().unwrap() };
    let (stride, side) = (format.stride as usize, 32);
    let lines: Vec<&[u8]> = data.chunks(stride).take(format.height as usize).collect();
    let mut parts: Vec<f64> = vec![];
    for rows in lines.chunks_exact(side).step_by(3) {
        for left in (0..format.width as usize - side).step_by(3 * side) {
            let differences = rows.iter().flat_map(|row| row[left..left + side].windows(3));
            let sum: i32 = differences.map(|v| (i32::from(v[0]) + i32::from(v[2]) - 2 * i32::from(v[1])).abs()).sum();
            parts.push(f64::from(sum) / (side * (side - 2)) as f64);
        }
    }
    parts.sort_by(f64::total_cmp);
    let smoothest = &parts[..parts.len() / 10];
    smoothest.iter().sum::<f64>() / smoothest.len() as f64
}

/// How many percent of the picture are white.
fn clipped(buffer: &DmaBuf, format: &PixelFormat) -> f64 {
    // SAFETY: as above.
    let data = unsafe { buffer.map().unwrap() };
    let lines = data.chunks(format.stride as usize).take(format.height as usize);
    let white: usize = lines.map(|line| line[..format.width as usize].iter().filter(|v| **v >= 250).count()).sum();
    100.0 * white as f64 / f64::from(format.width * format.height)
}

/// Photos from raw frames show the same as these, and more frames leave less noise. A single
/// photo can have still less, because its filters are stronger. High dynamic range leaves
/// less of the picture white.
#[test]
#[ignore = "needs a phone with the photo processors of Titan 170"]
fn photos_from_raw_frames() {
    let tuning = std::env::var("PARFOCAL_TUNING").expect("PARFOCAL_TUNING is not set");
    let (path, _, graph) = camss();
    let device = CamssDevice::open(&path).unwrap();
    let mut wrong = vec![];
    for (size, name) in TUNING {
        let has = |camera: &&Camera| sizes(&graph, camera).unwrap().contains(&size);
        let Some(camera) = graph.cameras().into_iter().find(|c| has(&c)) else {
            println!("{name}: no such camera");
            continue;
        };
        let mut backend = CamssBackend::new(device.clone());
        let config =
            backend.configure_streams(&graph, &camera, StreamUse::Still { max_pixels: size.0 * size.1 }).unwrap();
        let format = config.format;
        assert_eq!((format.width, format.height), size);
        let tree = |end: &str| fs::read(Path::new(&tuning).join(format!("{name}-photo{end}.tree"))).unwrap();
        let (mut developer, pixels) = Developer::open(&tree(""), Some(&tree("-merged")), format).unwrap();

        let buffers: Vec<DmaBuf> =
            backend.allocate_dmabufs(18).unwrap().iter().map(|b| b.try_clone().unwrap()).collect();
        let state = backend.sensor_state().unwrap();
        // Dark enough for noise. Later frames have the exposure of the darker and brighter
        // pictures for high dynamic range.
        let lines = state.exposure_lines.max / 4;
        let phases = [(0.0, 12), (-2.0, 1), (1.0, 1), (-3.0, 1)];
        let lines_for = |stops: f32| (lines as f32 * stops.exp2()) as i32;
        let controls = |stops| FrameControls {
            exposure_lines: Some(lines_for(stops)),
            analogue_gain: Some(state.analogue_gain.max),
            ..Default::default()
        };
        for index in 0..buffers.len() as u32 {
            backend.queue_request(index, &controls(0.0)).unwrap();
        }
        backend.start().unwrap();
        let mut frames = vec![];
        for (stops, count) in phases {
            // The first ones have other settings.
            let mut skip = 8;
            let mut wanted = count;
            for _ in 0..400 {
                match backend.handle_frame_done().unwrap() {
                    Some(frame) if skip > 0 => {
                        skip -= 1;
                        backend.queue_request(frame.index, &controls(stops)).unwrap();
                    }
                    Some(frame) => {
                        wanted -= 1;
                        frames.push((frame.index, stops));
                    }
                    None => sleep(Duration::from_millis(5)),
                }
                if wanted == 0 {
                    break;
                }
            }
            assert_eq!(wanted, 0, "{name}: no frames");
        }
        let mode = config.sensor.unwrap();
        let settings = |stops: f32| IspSettings {
            black_level: [0.0625; 4],
            exposure_ns: f64::from(lines_for(stops)) * mode.line_ns,
            // About right for the highest gain of these sensors.
            gain: 8.0,
            digital_gain: 1.0,
            white_balance: [1.9, 1.0, 1.9],
            colour_matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            lens_shading: None,
            shading_gains: None,
            crop: Rect { left: 0, top: 0, width: mode.size.0, height: mode.size.1 },
            meter: None,
            light: None,
            focus: None,
        };
        let raws: Vec<_> = frames.iter().map(|(i, stops)| (&buffers[*i as usize], settings(*stops))).collect();
        let light: Vec<f64> = brightness(raws[0].0, &format, format.width as usize / 4 * 5)
            .iter()
            .map(|v| (v - 16.0).max(0.0).sqrt())
            .collect();
        let turned: Vec<f64> = light.iter().rev().copied().collect();
        let mut choice = Choice::new(&tree("-merged")).unwrap();
        let mut plan =
            |lux, wish| choice.frame(&Scene { lux, gain: 8.0, contrast: 1.0, bright: Some((0, 0)), zoom: 1.0 }, wish);
        let mut plans = vec![Plan::single(), Plan::equal(Kind::Merged, 3), Plan::equal(Kind::Merged, 5)];
        for (lux, wish) in [(200.0, Wish::HighDynamicRange), (500.0, Wish::HighDynamicRange), (500.0, Wish::Night)] {
            // Not every camera has all of them.
            let plan = plan(lux, wish);
            if plan.kind != Kind::Merged && !plans.contains(&plan) {
                plans.push(plan);
            }
        }
        let (mut fewer, mut white) = (f64::INFINITY, 0.0);
        // The camera goes on in the meantime.
        for plan in plans {
            let mut left = raws.clone();
            let chosen: Vec<_> = plan
                .exposures()
                .into_iter()
                .map(|stops| {
                    let wanted = settings(stops.unwrap_or(0.0)).exposure_ns;
                    let found = left.iter().position(|(_, s)| s.exposure_ns == wanted).unwrap();
                    left.remove(found)
                })
                .collect();
            let (kind, count) = (plan.kind, chosen.len());
            let start = Instant::now();
            let made = developer.make(&chosen, &plan).unwrap();
            let photo = made.picture;
            let ms = start.elapsed().as_millis();
            let shown = brightness(&photo, &pixels, pixels.width as usize);
            let (mean, noise) = (shown.iter().sum::<f64>() / shown.len() as f64, noise(&photo, &pixels));
            let clipped = clipped(&photo, &pixels);
            // Lens shading and tones differ, so roughly. Upside down, it shows something else.
            let (same, other) = (correlation(&light, &shown), correlation(&turned, &shown));
            println!(
                "{name} {kind:?} {count}, made {:?} {}: {ms} ms, brightness {mean:.1}, noise {noise:.3}, \
                 white {clipped:.2} %, alike {same:.3}, turned {other:.3}",
                made.kind, made.frames
            );
            let better = match kind {
                Kind::Merged => noise < fewer,
                Kind::Hdr | Kind::LowLightHdr => clipped <= white,
                Kind::Single | Kind::Night => true,
            };
            if same < 0.6 || same < other + 0.2 || !better {
                wrong.push(format!("{name} {kind:?} {count}"));
            }
            if kind == Kind::Merged {
                (fewer, white) = (noise, clipped);
            }
        }
        backend.teardown().unwrap();
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}
