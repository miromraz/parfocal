//! Runs on a phone with free cameras: `hardware --ignored --nocapture`.

use parfocal_discovery::{MediaGraph, Roots};
use parfocal_pipeline::{
    camss::{CamssBackend, CamssDevice},
    Error, FrameControls, PipelineBackend, StreamUse,
};
use parfocal_v4l2::{Link, MediaDevice};
use std::{thread::sleep, time::Duration};

const FRAMES: u32 = 45;

fn enabled(media: &MediaDevice) -> Vec<Link> {
    media.topology().unwrap().links.into_iter().filter(Link::enabled).collect()
}

/// Starts every camera that can run next to the others, checks that no frame is lost,
/// and that everything is back as before afterwards. Then the rest get their turn.
#[test]
#[ignore = "needs a phone with Qualcomm CAMSS"]
fn cameras_stream_at_the_same_time() {
    let roots = Roots::default();
    let (path, media, graph) = roots
        .nodes("media")
        .unwrap()
        .into_iter()
        .find_map(|path| {
            let media = MediaDevice::open(&path).ok()?;
            let graph = MediaGraph::read(&roots, &path, &media).ok()?;
            (graph.bridge.info.driver == "qcom-camss").then_some((path, media, graph))
        })
        .expect("no CAMSS device");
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
