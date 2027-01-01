//! Only the camera thread polls driver descriptors or holds the camera during an ioctl.

use crate::{
    stream::{allocate, STALLED},
    CameraStream, Controls, Finished, Mode, SoftIspCamera, Status,
};
use parfocal_3a::Manual;
use parfocal_v4l2::DmaBuf;
use std::{
    io, mem,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
        unix::net::UnixDatagram,
    },
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex, Weak,
    },
    thread,
    time::Instant,
};

struct Progress {
    last: Instant,
    frames: Vec<Finished>,
    status: Option<Status>,
    error: Option<io::Error>,
}

enum Command {
    Start(Mode, bool, Weak<[DmaBuf]>, Weak<Mutex<Progress>>),
    Apply(Box<dyn FnOnce(&mut SoftIspCamera) + Send>),
    Release(u32),
}

pub struct Worker {
    commands: SyncSender<Command>,
    wake: UnixDatagram,
    progress: Option<Arc<Mutex<Progress>>>,
    outputs: Arc<[DmaBuf]>,
    manual: Manual,
    collecting: Arc<AtomicU64>,
}

impl Worker {
    pub fn new(camera: SoftIspCamera) -> io::Result<Self> {
        let manual = camera.manual();
        let (wake, socket) = UnixDatagram::pair()?;
        wake.set_nonblocking(true)?;
        socket.set_nonblocking(true)?;
        let (commands, rx) = mpsc::sync_channel(64);
        let collecting = Arc::<AtomicU64>::default();
        let count = collecting.clone();
        thread::Builder::new().name("parfocal-camera".into()).spawn(move || run(camera, rx, socket, count))?;
        Ok(Self { commands, wake, progress: None, outputs: [].into(), manual, collecting })
    }

    fn send(&self, command: Command) -> io::Result<()> {
        self.commands.try_send(command).map_err(|_| io::Error::other("camera thread unavailable"))?;
        let _ = self.wake.send(&[1]);
        Ok(())
    }

    pub(crate) fn apply(&self, change: impl FnOnce(&mut SoftIspCamera) + Send + 'static) {
        if let Err(e) = self.send(Command::Apply(Box::new(change))) {
            eprintln!("parfocald: {e}");
        }
    }

    pub fn manual(&self) -> Manual {
        self.manual
    }

    pub fn set_manual(&mut self, manual: Manual) {
        self.manual = manual;
        self.apply(move |camera| camera.set_manual(manual));
    }

    pub fn status(&self) -> Option<Status> {
        self.progress.as_ref()?.lock().unwrap().status
    }

    /// Odd while a photo collects frames. Counting keeps both edges of one shorter than a poll.
    pub(crate) fn collecting(&self) -> u64 {
        self.collecting.load(Ordering::Relaxed)
    }

    pub fn poll_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    pub fn process(&mut self) -> io::Result<Vec<Finished>> {
        while self.wake.recv(&mut [0]).is_ok() {}
        let Some(progress) = &self.progress else { return Ok(vec![]) };
        let mut p = progress.lock().unwrap();
        if let Some(e) = p.error.take() {
            return Err(e);
        }
        if p.last.elapsed() >= STALLED {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "camera driver stopped responding"));
        }
        Ok(mem::take(&mut p.frames))
    }

    fn start_with(&mut self, mode: Mode, mapped: bool, outputs: Arc<[DmaBuf]>) -> io::Result<()> {
        self.stop();
        let progress =
            Arc::new(Mutex::new(Progress { last: Instant::now(), frames: vec![], status: None, error: None }));
        self.send(Command::Start(mode, mapped, Arc::downgrade(&outputs), Arc::downgrade(&progress)))?;
        self.progress = Some(progress);
        self.outputs = outputs;
        Ok(())
    }
}

impl CameraStream for Worker {
    fn start(&mut self, mode: Mode) -> io::Result<()> {
        self.start_with(mode, false, allocate(mode)?)
    }

    fn start_mapped(&mut self, mode: Mode) -> io::Result<()> {
        self.start_with(mode, true, allocate(mode)?)
    }

    fn buffers(&self) -> &[DmaBuf] {
        &self.outputs
    }

    fn release(&mut self, buffer: u32) -> io::Result<()> {
        self.send(Command::Release(buffer))
    }

    fn control(&mut self, controls: Controls, focus: bool) {
        self.apply(move |camera| camera.control(controls, focus));
    }

    fn stop(&mut self) {
        if self.progress.take().is_some() {
            self.outputs = [].into();
            let _ = self.wake.send(&[1]);
        }
    }
}

fn run(mut camera: SoftIspCamera, commands: Receiver<Command>, socket: UnixDatagram, collecting: Arc<AtomicU64>) {
    let note = |camera: &SoftIspCamera| {
        if camera.collecting() != (collecting.load(Ordering::Relaxed) % 2 == 1) {
            collecting.fetch_add(1, Ordering::Relaxed);
            let _ = socket.send(&[1]);
        }
    };
    let mut current: Weak<Mutex<Progress>> = Weak::new();
    let mut mapped = false;
    loop {
        let mut result = Ok(());
        for _ in 0..64 {
            let cmd = if current.strong_count() == 0 {
                camera.stop();
                note(&camera);
                let Ok(command) = commands.recv() else { return };
                command
            } else {
                let Ok(command) = commands.try_recv() else { break };
                command
            };
            match cmd {
                Command::Start(mode, cpu, outputs, progress) => {
                    mapped = cpu;
                    current = progress;
                    if let Some(outputs) = outputs.upgrade().filter(|_| current.strong_count() > 0) {
                        result = camera.start_with(mode, outputs);
                    }
                }
                Command::Apply(change) => change(&mut camera),
                Command::Release(buffer) => result = camera.release(buffer),
            }
            note(&camera);
            if result.is_err() {
                break;
            }
        }
        if current.strong_count() == 0 {
            continue;
        }
        let result = result.and_then(|_| {
            let frames = camera.process();
            note(&camera);
            let frames = frames?;
            if mapped {
                for frame in &frames {
                    // SAFETY: the picture is finished and has not been published yet.
                    drop(unsafe { camera.buffers()[frame.buffer as usize].map() }.map_err(io::Error::other)?);
                }
            }
            Ok(frames)
        });
        let Some(progress) = current.upgrade() else { continue };
        let status = camera.status();
        let mut p = progress.lock().unwrap();
        p.last = Instant::now();
        p.status = status;
        match result {
            Ok(frames) if frames.is_empty() => {}
            Ok(frames) => {
                p.frames.extend(frames);
                let _ = socket.send(&[1]);
            }
            Err(e) => {
                p.error = Some(e);
                let _ = socket.send(&[1]);
                current = Weak::new();
                continue;
            }
        }
        drop(p);
        drop(progress);
        let mut fds = vec![socket.as_raw_fd()];
        fds.extend(camera.poll_fds().map(|fd| fd.as_raw_fd()));
        if wait(&fds, 30).is_err() {
            return;
        }
        while socket.recv(&mut [0]).is_ok() {}
    }
}

pub fn wait(fds: &[RawFd], timeout_ms: i32) -> io::Result<()> {
    let mut list: Vec<_> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    // SAFETY: the array lives across the call and has the given length.
    if unsafe { libc::poll(list.as_mut_ptr(), list.len() as _, timeout_ms) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{output_modes, stream::tests::camera};
    use std::time::Duration;

    #[test]
    fn one_blocked_camera_does_not_hold_up_another_or_its_watchdog() {
        let mut blocked = Worker::new(camera()).unwrap();
        let other = Worker::new(camera()).unwrap();
        let (entered, started) = mpsc::channel();
        let (hold, wait) = mpsc::channel::<()>();
        blocked.apply(move |_| {
            entered.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(3));
        });
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        blocked.start_with(output_modes(&[(1280, 720)])[0], false, [].into()).unwrap();
        let (sent, received) = mpsc::channel();
        other.apply(move |_| sent.send(()).unwrap());
        received.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(blocked.process().unwrap().is_empty());
        blocked.progress.as_ref().unwrap().lock().unwrap().last -= STALLED;
        assert_eq!(blocked.process().unwrap_err().kind(), io::ErrorKind::TimedOut);
        blocked.stop();
        drop(blocked);
        hold.send(()).unwrap();
    }
}
