//! Test source for tests/pipewire.sh. No camera access.
use parfocal_3a::FocusState;
use parfocal_daemon::{
    CameraDescription, CameraStream, Controls, Daemon, Frontend, FrontendEvent, Mode, PipeWireFrontend,
};
use parfocal_discovery::Facing;
use parfocal_v4l2::{DmaBuf, FourCc, PixelFormat};
use std::{
    cell::{Cell, RefCell},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::FileExt,
    },
    rc::Rc,
    time::{Duration, Instant},
};

fn allocate(size: u64) -> io::Result<(File, DmaBuf)> {
    // SAFETY: static, nul-terminated memfd name.
    let fd = unsafe { libc::memfd_create(c"test-frame".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: adopt the new descriptor once.
    let file = unsafe { File::from_raw_fd(fd) };
    let size = size.next_multiple_of(4096);
    file.set_len(size)?;
    let fd = if std::env::var_os("UDMABUF").is_some() {
        let dev = File::open("/dev/udmabuf")?;
        // SAFETY: fcntl takes an integer seal flag. UDMABUF_CREATE takes
        // { u32 memfd, u32 flags, u64 offset, u64 size } on little endian Linux.
        let result = unsafe {
            if libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::ioctl(dev.as_raw_fd(), 0x40187542, &[fd as u64 | (1 << 32), 0, size])
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful UDMABUF_CREATE returns a new file descriptor.
        unsafe { OwnedFd::from_raw_fd(result) }
    } else {
        file.try_clone()?.into()
    };
    Ok((file, DmaBuf::from_fd(fd).map_err(io::Error::other)?))
}

#[derive(Default)]
struct TestSource {
    files: Vec<File>,
    buffers: Vec<DmaBuf>,
    pixels: Vec<u8>,
    pending: [bool; 8],
    published: u32,
    released: u32,
}

impl CameraStream for TestSource {
    fn start(&mut self, mode: Mode) -> io::Result<()> {
        println!("START {}", mode.format.fourcc);
        let f = mode.format;
        self.pixels = vec![0; f.size as usize];
        self.pixels[(f.stride * f.height) as usize..].fill(123);
        for _ in 0..8 {
            let (file, buf) = allocate(f.size.into())?;
            self.files.push(file);
            self.buffers.push(buf);
        }
        Ok(())
    }
    fn buffers(&self) -> &[DmaBuf] {
        &self.buffers
    }
    fn release(&mut self, buffer: u32) -> io::Result<()> {
        if !std::mem::take(&mut self.pending[buffer as usize]) {
            return Err(io::Error::other("duplicate release"));
        }
        self.released += 1;
        if std::path::Path::new("fail-next").exists() {
            return Err(io::Error::other("test capture error"));
        }
        Ok(())
    }
    fn control(&mut self, controls: Controls, focus: bool) {
        println!("CONTROL {controls:?} {focus}");
    }
    fn stop(&mut self) {
        println!("STOP {} {} {}", self.published, self.released, self.pending.iter().filter(|v| **v).count());
        *self = Self::default();
    }
}

fn mode(code: &[u8; 4], stride: u32, size: u32) -> Mode {
    Mode {
        format: PixelFormat { width: 128, height: 64, fourcc: FourCc(u32::from_le_bytes(*code)), stride, size },
        fps: (30, 1),
    }
}

fn main() -> io::Result<()> {
    let mut daemon = Daemon::default();
    daemon.register("test".into(), vec![], TestSource::default())?;
    let daemon = Rc::new(RefCell::new(daemon));
    let handler = daemon.clone();
    let focused = Rc::new(Cell::new(false));
    let focus_flag = focused.clone();
    let mut pw = PipeWireFrontend::new(move |event: FrontendEvent<'_>| {
        focus_flag.set(focus_flag.get() || matches!(event, FrontendEvent::Control { focus: true, .. }));
        handler.borrow_mut().handle(event)
    })?;
    pw.add_camera(CameraDescription {
        id: "test".into(),
        name: "Parfocal Test".into(),
        facing: Some(Facing::Front),
        rotation: Some(90),
        area: (128, 64),
        autofocus: true,
        max_gain: 32,
        mappable: true,
        flash: None,
        hdr_video: false,
        modes: vec![
            mode(b"NV12", 128, 12288),
            mode(b"YUYV", 256, 16384),
            mode(b"AR24", 512, 32768),
            mode(b"XR24", 512, 32768),
        ],
    })?;
    let mut tick = Instant::now();
    let mut seq = 0;
    loop {
        let mut p = libc::pollfd { fd: pw.poll_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one live pollfd for the duration of poll.
        unsafe {
            libc::poll(&mut p, 1, 5);
        }
        if let Err(e) = pw.dispatch() {
            eprintln!("dispatch: {e}");
            if let Some(id) = pw.failed_camera() {
                println!("FAILED {id}");
            }
            continue;
        }
        if focused.take() {
            pw.set_focus_state("test", Some(FocusState::Focused));
        }
        if Instant::now() < tick {
            continue;
        }
        tick = Instant::now() + Duration::from_nanos(33_333_333);
        let mut owner = daemon.borrow_mut();
        let Some(source) = owner.active("test") else {
            continue;
        };
        let Some(i) = (0..8).map(|offset| (source.published as usize + offset) % 8).find(|&i| !source.pending[i])
        else {
            continue;
        };
        source.pending[i] = true;
        source.published += 1;
        seq += 1;
        source.pixels[..8192].fill(seq as u8);
        source.files[i].write_all_at(&source.pixels, 0)?;
        drop(owner);
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime initializes a valid timespec.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time);
        }
        // Model four sensor frames waiting while a second camera takes two seconds to start.
        if seq <= 4 {
            time.tv_sec -= 2;
        }
        pw.publish("test", i as u32, seq, time.tv_sec * 1_000_000_000 + time.tv_nsec)?;
    }
}
