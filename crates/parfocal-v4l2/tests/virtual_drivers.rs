//! Runs the ioctl wrappers against the kernel's virtual drivers, `vivid` and `vimc`.
//! Needs root, so the tests are ignored by default. `tests/vm/run.sh` runs them in a VM.

use parfocal_v4l2::*;
use std::{
    fs,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    path::PathBuf,
};

const BRIGHTNESS: u32 = 0x0098_0900; // V4L2_CID_BRIGHTNESS

fn media(driver: &str) -> MediaDevice {
    (0..16)
        .filter_map(|n| MediaDevice::open(&PathBuf::from(format!("/dev/media{n}"))).ok())
        .find(|m| m.info().unwrap().driver == driver)
        .unwrap_or_else(|| panic!("load the {driver} module first"))
}

fn node(entity: &Entity) -> PathBuf {
    let (major, minor) = entity.devnode.unwrap();
    let uevent = fs::read_to_string(format!("/sys/dev/char/{major}:{minor}/uevent")).unwrap();
    PathBuf::from("/dev").join(uevent.lines().find_map(|l| l.strip_prefix("DEVNAME=")).unwrap())
}

fn wait(fd: BorrowedFd<'_>, events: i16) {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
    // SAFETY: one valid pollfd.
    assert_eq!(unsafe { libc::poll(&mut p, 1, 10_000) }, 1, "nothing happened for 10 s");
    assert_ne!(p.revents & events, 0, "poll returned {:#x}", p.revents);
}

fn vivid_capture(media: &MediaDevice) -> VideoNode {
    let topology = media.topology().unwrap();
    let entity = topology.entities.iter().find(|e| e.name.ends_with("-vid-cap")).expect("no capture entity");
    VideoNode::open(&node(entity)).unwrap()
}

#[test]
#[ignore = "needs the vivid module and root"]
fn capture_exports_buffers_and_counts_frames() {
    let video = vivid_capture(&media("vivid"));
    let want = video.format().unwrap();
    let got = video.set_format(640, 360, FourCc(u32::from_le_bytes(*b"YUYV"))).unwrap();
    assert_eq!((got.width, got.height, got.stride, got.size), (640, 360, 1280, 640 * 360 * 2), "was {want:?}");

    let mut pool = video.into_pool(4).unwrap();
    let count = pool.buffers().len();
    assert!(count >= 2);
    for buffer in pool.buffers() {
        assert!(buffer.size() >= got.size as usize);
        assert_eq!(buffer.try_clone().unwrap().size(), buffer.size());
        let link = fs::read_link(format!("/proc/self/fd/{}", buffer.as_fd().as_raw_fd())).unwrap();
        assert!(link.to_string_lossy().contains("dmabuf"), "exported {link:?}");
    }
    assert_eq!(pool.dequeue().unwrap_err().errno(), Some(libc::EINVAL), "not streaming yet");
    for round in 0..2 {
        (0..count as u32).for_each(|i| pool.queue(i, None).unwrap());
        pool.start().unwrap();
        let mut last = None;
        for _ in 0..6 {
            wait(pool.as_fd(), libc::POLLIN);
            let frame = pool.dequeue().unwrap().expect("poll said a frame was ready");
            assert_eq!((frame.bytes_used, frame.corrupt), (got.size, false), "round {round}");
            assert!(last.is_none_or(|(s, t)| frame.sequence > s && frame.timestamp_ns > t));
            last = Some((frame.sequence, frame.timestamp_ns));
            // SAFETY: the driver is done with the frame and gets the buffer back below.
            let picture = unsafe { pool.buffers()[frame.index as usize].map() }.unwrap();
            assert!(picture.iter().any(|&byte| byte != picture[0]), "the test pattern is not one flat value");
            drop(picture);
            pool.queue(frame.index, None).unwrap();
        }
        pool.stop().unwrap();
    }
}

#[test]
#[ignore = "needs the vivid module and root"]
fn requests_tie_controls_to_frames() {
    let media = media("vivid");
    let video = vivid_capture(&media);
    let before = video.control(BRIGHTNESS).unwrap();
    let mut pool = video.into_pool(3).unwrap();
    assert!(pool.supports_requests());
    let requests: Vec<Request> = (0..2).map(|_| media.alloc_request().unwrap()).collect();
    let mut value = before.min;
    let submit = |pool: &BufferPool, index: usize, value: i32| {
        pool.node().set_controls(&[(BRIGHTNESS, value)], Some(&requests[index])).unwrap();
        pool.queue(index as u32, Some(&requests[index])).unwrap();
        requests[index].queue().unwrap();
    };
    for index in 0..requests.len() {
        value += 10;
        submit(&pool, index, value);
    }
    assert_eq!(pool.node().control(BRIGHTNESS).unwrap().value, before.value, "applied before its frame");
    pool.start().unwrap();
    for frame_number in 0..6 {
        let index = frame_number % requests.len();
        wait(requests[index].as_fd(), libc::POLLPRI);
        wait(pool.as_fd(), libc::POLLIN);
        assert_eq!(pool.dequeue().unwrap().unwrap().index, index as u32);
        // A finished request refuses changes until it is reset.
        let again = pool.node().set_controls(&[(BRIGHTNESS, 1)], Some(&requests[index]));
        assert_eq!(again.unwrap_err().errno(), Some(libc::EBUSY));
        requests[index].reinit().unwrap();
        value += 10;
        submit(&pool, index, value);
    }
    pool.stop().unwrap();
    let after = pool.node().control(BRIGHTNESS).unwrap().value;
    assert!(after > before.min && after <= value, "brightness is {after}");
}

#[test]
#[ignore = "needs the vimc module and root"]
fn subdevice_formats_selections_and_links() {
    let media = media("vimc");
    assert_eq!(media.alloc_request().unwrap_err().errno(), Some(libc::ENOTTY), "vimc has no Request API");
    let topology = media.topology().unwrap();
    let entity = |name: &str| topology.entities.iter().find(|e| e.name == name).expect(name);

    let sensor = Subdev::open(&node(entity("Sensor A"))).unwrap();
    assert_eq!(entity("Sensor A").function, function::SENSOR);
    let active = sensor.format(0, Which::Active).unwrap();
    let want = MbusFormat { width: 320, height: 240, code: BayerOrder::BGGR.mbus() };
    assert_eq!(sensor.set_format(0, Which::Try, want).unwrap(), want);
    assert_eq!(sensor.format(0, Which::Try).unwrap(), want);
    assert_eq!(sensor.format(0, Which::Active).unwrap(), active, "TRY changed the hardware state");
    assert_eq!(sensor.set_format(0, Which::Active, want).unwrap(), want);
    assert_eq!(sensor.format(0, Which::Active).unwrap(), want);
    sensor.set_format(0, Which::Active, active).unwrap();
    assert_eq!(sensor.format(9, Which::Active).unwrap_err().errno(), Some(libc::EINVAL));

    let old = sensor.control(BRIGHTNESS).unwrap();
    sensor.set_controls(&[(BRIGHTNESS, old.min + 1)], None).unwrap();
    assert_eq!(sensor.control(BRIGHTNESS).unwrap().value, old.min + 1);
    sensor.set_controls(&[(BRIGHTNESS, old.max + 1)], None).unwrap();
    assert_eq!(sensor.control(BRIGHTNESS).unwrap().value, old.max, "the kernel clamps integer controls");
    let error = sensor.set_controls(&[(control::FOCUS_ABSOLUTE, 1)], None).unwrap_err();
    assert_eq!(error.errno(), Some(libc::EINVAL), "a sensor without this control has to say so");
    sensor.set_controls(&[(BRIGHTNESS, old.value)], None).unwrap();

    let scaler = Subdev::open(&node(entity("Scaler"))).unwrap();
    let bounds = scaler.selection(0, Which::Active, selection::CROP_BOUNDS).unwrap();
    let crop = Rect { left: 0, top: 0, width: bounds.width / 2, height: bounds.height / 2 };
    assert_eq!(scaler.set_selection(0, Which::Active, selection::CROP, crop).unwrap(), crop);
    assert_eq!(scaler.selection(0, Which::Active, selection::CROP).unwrap(), crop);
    scaler.set_selection(0, Which::Active, selection::CROP, bounds).unwrap();

    let state = |link: &Link| {
        let now = media.topology().unwrap();
        now.links.iter().find(|l| (l.source, l.sink) == (link.source, link.sink)).unwrap().enabled()
    };
    let free = topology.links.iter().find(|l| !l.immutable()).expect("no changeable link");
    media.setup_link(free, !free.enabled()).unwrap();
    assert_eq!(state(free), !free.enabled());
    media.setup_link(free, free.enabled()).unwrap();
    assert_eq!(state(free), free.enabled());
    let fixed = topology.links.iter().find(|l| l.immutable()).expect("no fixed link");
    assert_eq!(media.setup_link(fixed, false).unwrap_err().errno(), Some(libc::EINVAL));
}

#[test]
fn other_devices_are_refused() {
    let null = MediaDevice::open("/dev/null".as_ref()).unwrap();
    let error = null.info().unwrap_err();
    assert_eq!((error.op.as_str(), error.errno()), ("MEDIA_IOC_DEVICE_INFO", Some(libc::ENOTTY)));
    assert!(null.topology().is_err() && null.alloc_request().is_err());
    assert!(VideoNode::open("/dev/null".as_ref()).is_err());
    let missing = Subdev::open("/dev/v4l-subdev-missing".as_ref()).unwrap_err();
    assert!(missing.to_string().contains("/dev/v4l-subdev-missing"), "{missing}");
}

#[test]
#[ignore = "needs the vivid module and root"]
fn vivid_raw_storage() {
    let media = media("vivid");
    let formats = vivid_capture(&media).formats().unwrap();
    for code in [b"BA81", b"RG10", b"GB12", b"GREY", b"Y10 ", b"Y12 "] {
        let fourcc = FourCc(u32::from_le_bytes(*code));
        assert!(formats.contains(&fourcc), "{fourcc}");
        let raw = RawFormat::from_fourcc(fourcc).unwrap();
        let video = vivid_capture(&media);
        let got = video.set_format(640, 360, fourcc).unwrap();
        assert_eq!(got.fourcc, fourcc);
        assert!(got.stride >= raw.packing.line_bytes(got.width));
        let mut pool = video.into_pool(3).unwrap();
        for index in 0..pool.buffers().len() {
            pool.queue(index as u32, None).unwrap();
        }
        pool.start().unwrap();
        wait(pool.as_fd(), libc::POLLIN);
        let frame = pool.dequeue().unwrap().unwrap();
        assert!(!frame.corrupt && frame.bytes_used >= got.stride * got.height);
        // SAFETY: this buffer stays dequeued until the mapping is dropped.
        let data = unsafe { pool.buffers()[frame.index as usize].map() }.unwrap();
        let row = &data[(got.height / 2 * got.stride) as usize..];
        assert!((1..got.width as usize).any(|x| raw.packing.sample(row, x) != raw.packing.sample(row, 0)));
        drop(data);
        pool.stop().unwrap();
    }
}
