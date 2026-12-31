//! Run with parfocal-v4l2/tests/vm/run.sh.

use parfocal_discovery::{BackendKind, MediaGraph, Profiles, Roots};
use parfocal_pipeline::{
    generic, CaptureBackend, CaptureDevice, ControlTiming, Error, FrameControls, PipelineBackend, StreamUse,
};
use parfocal_v4l2::{MediaDevice, RawFormat};
use std::os::fd::AsRawFd;

#[test]
#[ignore = "needs the vimc kernel driver"]
fn vimc_raw_capture_and_restart() {
    let roots = Roots::default();
    let (path, media) = roots
        .nodes("media")
        .unwrap()
        .into_iter()
        .find_map(|p| {
            let m = MediaDevice::open(&p).ok()?;
            (m.info().ok()?.driver == "vimc").then_some((p, m))
        })
        .expect("load vimc");
    let graph = MediaGraph::read(&roots, &path, &media).unwrap();
    let device = CaptureDevice::open(&path).unwrap();
    let mut backend = CaptureBackend::generic(device.clone());
    let mut other = CaptureBackend::generic(device);
    let cameras: Vec<_> =
        graph.cameras().into_iter().filter(|c| graph.entities[&c.sensor].name.starts_with("Sensor ")).collect();
    assert_eq!(cameras.len(), 2);
    for camera in &cameras {
        assert_eq!(Profiles::default().backend(&graph, camera), Some(BackendKind::GenericRaw));
        assert!(backend.match_topology(&graph, camera));
        assert!(!generic::sizes(&graph, camera).unwrap().is_empty());
        let routes = graph.raw_routes(camera.sensor, &Default::default());
        assert_eq!(routes.len(), 1);
        assert!(graph.entities[&routes[0][0].sink.entity].name.starts_with("Raw Capture"));
        for size in [(320, 240), (640, 360)] {
            let stream = StreamUse::Preview { min_size: size };
            let config = backend.configure_streams(&graph, camera, stream).unwrap();
            assert!(matches!(other.configure_streams(&graph, camera, stream), Err(Error::Busy(_))));
            let f = config.format;
            assert_eq!((f.width, f.height), size);
            let raw = RawFormat::from_fourcc(f.fourcc).unwrap();
            assert_eq!(raw.bayer, config.bayer);
            assert!(raw.bayer.is_some());
            let buffers = backend.allocate_dmabufs(3).unwrap();
            let buffers: Vec<_> = buffers.iter().map(|b| b.try_clone().unwrap()).collect();
            for index in 0..buffers.len() {
                assert_eq!(
                    backend.queue_request(index as u32, &FrameControls::default()).unwrap(),
                    ControlTiming::Delayed
                );
            }
            backend.start().unwrap();
            let mut last = None;
            for _ in 0..5 {
                let mut poll = libc::pollfd { fd: backend.poll_fds()[0].as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one live capture descriptor.
                assert_eq!(unsafe { libc::poll(&mut poll, 1, 10000) }, 1);
                let frame = backend.handle_frame_done().unwrap().unwrap();
                assert!(!frame.corrupt && frame.bytes_used >= f.stride * f.height);
                assert!(last.is_none_or(|(s, t)| frame.sequence > s && frame.timestamp_ns > t));
                last = Some((frame.sequence, frame.timestamp_ns));
                // SAFETY: the capture buffer is dequeued until after the mapping is dropped.
                let data = unsafe { buffers[frame.index as usize].map() }.unwrap();
                assert!(data[..frame.bytes_used as usize].iter().any(|b| *b != data[0]));
                drop(data);
                backend.queue_request(frame.index, &FrameControls::default()).unwrap();
            }
            backend.teardown().unwrap();
            assert!(backend.poll_fds().is_empty());
            assert_eq!(media.topology().unwrap().links, graph.links);
        }
    }
}
