use crate::{Controls, FrontendEvent, Mode};
use parfocal_v4l2::DmaBuf;
use std::{collections::HashMap, io};

/// Owns the sensor, processing pipeline and one pool of finished frames.
pub trait CameraStream {
    /// Allocate fresh output buffers and start capture.
    fn start(&mut self, mode: Mode) -> io::Result<()>;
    fn buffers(&self) -> &[DmaBuf];
    fn release(&mut self, buffer: u32) -> io::Result<()>;
    fn control(&mut self, controls: Controls, focus: bool);
    /// Close all devices, including after a partial start.
    fn stop(&mut self);
}

struct Camera<C> {
    incarnation: u64,
    stream: C,
    resources: Vec<String>,
    mode: Option<Mode>,
    users: usize,
}

/// One owner per camera. PipeWire counts all links to its output as one subscription.
pub struct Daemon<C: CameraStream> {
    cameras: HashMap<String, Camera<C>>,
    serial: u64,
}

impl<C: CameraStream> Default for Daemon<C> {
    fn default() -> Self {
        Self { cameras: HashMap::new(), serial: 0 }
    }
}

impl<C: CameraStream> Daemon<C> {
    /// Cameras with a shared resource name cannot run together.
    pub fn register(&mut self, id: String, resources: Vec<String>, stream: C) -> io::Result<()> {
        if self.cameras.contains_key(&id) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        self.serial += 1;
        let camera = Camera { incarnation: self.serial, stream, resources, mode: None, users: 0 };
        self.cameras.insert(id, camera);
        Ok(())
    }

    /// Forget a camera that is gone. Its stream stops first.
    pub fn unregister(&mut self, id: &str) {
        if let Some(mut camera) = self.cameras.remove(id) {
            if camera.users > 0 {
                camera.stream.stop();
            }
        }
    }

    /// Unique within this daemon, even if a camera returns with the same ID.
    pub fn incarnation(&self, id: &str) -> Option<u64> {
        self.cameras.get(id).map(|c| c.incarnation)
    }

    /// Access camera controls even while no client is streaming.
    #[cfg(feature = "dbus")]
    pub fn camera(&mut self, id: &str) -> Option<&mut C> {
        self.cameras.get_mut(id).map(|c| &mut c.stream)
    }

    pub fn active(&mut self, id: &str) -> Option<&mut C> {
        self.cameras.get_mut(id).filter(|c| c.users > 0).map(|c| &mut c.stream)
    }

    /// Release every subscription after a capture error. A late Stop is harmless.
    pub fn fail(&mut self, id: &str) {
        if let Some(c) = self.cameras.get_mut(id).filter(|c| c.users != 0) {
            c.users = 0;
            c.mode = None;
            c.stream.stop();
        }
    }

    pub fn handle(&mut self, event: FrontendEvent<'_>) -> io::Result<()> {
        match event {
            FrontendEvent::Start { camera, mode, buffers } => {
                let current = self.cameras.get(camera).ok_or(io::ErrorKind::NotFound)?;
                if current.mode.is_some_and(|m| m != mode)
                    || (current.users == 0
                        && self.cameras.values().any(|other| {
                            other.users > 0 && other.resources.iter().any(|r| current.resources.contains(r))
                        }))
                {
                    return Err(io::ErrorKind::ResourceBusy.into());
                }
                let c = self.cameras.get_mut(camera).unwrap();
                if c.users == 0 {
                    if let Err(e) = c.stream.start(mode) {
                        c.stream.stop();
                        return Err(e);
                    }
                }
                if let Err(e) = buffers.share_buffers(c.stream.buffers()) {
                    if c.users == 0 {
                        c.stream.stop();
                    }
                    return Err(e);
                }
                c.mode = Some(mode);
                c.users += 1;
            }
            FrontendEvent::Stop { camera } => {
                let c = self.cameras.get_mut(camera).ok_or(io::ErrorKind::NotFound)?;
                if c.users > 0 {
                    c.users -= 1;
                    if c.users == 0 {
                        c.stream.stop();
                        c.mode = None;
                    }
                }
            }
            FrontendEvent::Control { camera, controls, focus } => {
                self.cameras.get_mut(camera).ok_or(io::ErrorKind::NotFound)?.stream.control(controls, focus);
            }
            FrontendEvent::Released { camera, buffer } => {
                if let Err(e) = self.active(camera).ok_or(io::ErrorKind::NotConnected)?.release(buffer) {
                    self.fail(camera);
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

impl<C: CameraStream> Drop for Daemon<C> {
    fn drop(&mut self) {
        for c in self.cameras.values_mut().filter(|c| c.users > 0) {
            c.stream.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BufferOffer;
    use parfocal_v4l2::{FourCc, PixelFormat};

    #[cfg(feature = "dbus")]
    impl Daemon<crate::SoftIspCamera> {
        // A restart keeps the subscription while the camera has no readings.
        pub(crate) fn simulate_restart(&mut self, id: &str) {
            self.cameras.get_mut(id).unwrap().users = 1;
        }
    }

    #[derive(Default)]
    struct Mock {
        starts: usize,
        stops: usize,
        returned: Vec<u32>,
        fail: bool,
    }
    impl CameraStream for Mock {
        fn start(&mut self, _: Mode) -> io::Result<()> {
            self.starts += 1;
            if std::mem::take(&mut self.fail) {
                return Err(io::Error::other("capture failed"));
            }
            Ok(())
        }
        fn buffers(&self) -> &[DmaBuf] {
            &[]
        }
        fn release(&mut self, index: u32) -> io::Result<()> {
            if std::mem::take(&mut self.fail) {
                return Err(io::Error::other("lost camera"));
            }
            self.returned.push(index);
            Ok(())
        }
        fn control(&mut self, _: Controls, _: bool) {}
        fn stop(&mut self) {
            self.stops += 1;
        }
    }
    fn start(d: &mut Daemon<Mock>, camera: &str, fps: u32) -> io::Result<()> {
        let mode = Mode {
            format: PixelFormat {
                width: 128,
                height: 64,
                stride: 128,
                size: 12288,
                fourcc: FourCc(u32::from_le_bytes(*b"NV12")),
            },
            fps: (fps, 1),
        };
        d.handle(FrontendEvent::Start { camera, mode, buffers: &mut BufferOffer::default() })
    }
    fn setup() -> Daemon<Mock> {
        let mut d = Daemon::default();
        for (camera, resource) in [("front", "isp"), ("rear", "isp"), ("usb", "usb")] {
            d.register(camera.into(), vec![resource.into()], Mock::default()).unwrap();
        }
        d
    }
    #[test]
    fn one_owner_and_last_close() {
        let mut d = setup();
        assert!(d.register("front".into(), vec![], Mock::default()).is_err());
        start(&mut d, "front", 30).unwrap();
        start(&mut d, "front", 30).unwrap();
        assert_eq!(d.active("front").unwrap().starts, 1);
        assert!(start(&mut d, "front", 60).is_err());
        d.handle(FrontendEvent::Stop { camera: "front" }).unwrap();
        d.handle(FrontendEvent::Released { camera: "front", buffer: 4 }).unwrap();
        assert_eq!(d.active("front").unwrap().returned, [4]);
        d.handle(FrontendEvent::Stop { camera: "front" }).unwrap();
        assert!(d.active("front").is_none());
        assert_eq!(d.cameras["front"].stream.stops, 1);
        start(&mut d, "front", 60).unwrap();
    }
    #[test]
    fn only_overlapping_resources_conflict() {
        let mut d = setup();
        start(&mut d, "rear", 30).unwrap();
        assert_eq!(start(&mut d, "front", 30).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        start(&mut d, "usb", 30).unwrap();
        d.handle(FrontendEvent::Stop { camera: "rear" }).unwrap();
        start(&mut d, "front", 30).unwrap();
        assert_eq!(d.cameras["front"].stream.starts, 1);
    }
    #[test]
    fn release_failure_ends_all_subscriptions_and_frees_resources() {
        let mut d = setup();
        start(&mut d, "rear", 30).unwrap();
        start(&mut d, "rear", 30).unwrap();
        d.active("rear").unwrap().fail = true;
        assert!(d.handle(FrontendEvent::Released { camera: "rear", buffer: 2 }).is_err());
        assert!(d.active("rear").is_none());
        d.handle(FrontendEvent::Stop { camera: "rear" }).unwrap();
        assert_eq!(d.cameras["rear"].stream.stops, 1);
        start(&mut d, "front", 30).unwrap();
    }

    #[test]
    fn failed_start_unwinds_and_can_retry() {
        let mut d = setup();
        d.cameras.get_mut("front").unwrap().stream.fail = true;
        assert!(start(&mut d, "front", 30).is_err());
        assert!(d.active("front").is_none());
        assert_eq!(d.cameras["front"].stream.stops, 1);
        start(&mut d, "front", 30).unwrap();
        assert_eq!(d.active("front").unwrap().starts, 2);
    }
}
