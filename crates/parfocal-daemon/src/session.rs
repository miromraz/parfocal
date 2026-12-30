//! Connects the control loop of one stream with the services that the phone's profile names.

use crate::{
    service::{ExposureService, PhotoExposure, Wishes},
    SAME_APP,
};
use parfocal_3a::{ControlLoop, Decision, Manual};
use parfocal_discovery::ControlService;
use parfocal_v4l2::Rect;
use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
    thread,
};

pub(crate) struct Session {
    /// Of the camera, for messages.
    name: String,
    exposure: ExposureService,
    /// The newest one.
    decision: Decision,
    line_ns: f64,
}

/// Services for readouts that they know. One of them has to be there now.
pub(crate) fn readouts(services: &[ControlService]) -> Vec<(u32, u32)> {
    services.iter().filter(|s| s.exposure.exists()).map(|s| s.readout).collect()
}

impl Session {
    /// `None` means that our own control has to do it.
    pub fn open(
        name: &str,
        services: &[ControlService],
        readout: (u32, u32),
        line_ns: f64,
        video: bool,
    ) -> Option<Self> {
        let service = services.iter().find(|s| s.readout == readout)?;
        let path = service.exposure_video.as_ref().filter(|_| video).unwrap_or(&service.exposure);
        match ExposureService::connect(path) {
            Ok(exposure) => {
                eprintln!("{name}: {} decides the exposure", path.display());
                Some(Self { name: name.into(), decision: exposure.first, exposure, line_ns })
            }
            Err(e) => {
                eprintln!("{name}: {}: {e}, using our own control", path.display());
                None
            }
        }
    }

    /// Take over before the stream starts.
    pub fn start(&self, control: &mut ControlLoop) {
        control.follow(self.decision);
    }

    /// What the user or an app wants. `meter` is a part of the readout.
    pub fn wish(&mut self, manual: &Manual, meter: Option<Rect>, readout: (u32, u32)) {
        let part = |r: Rect| {
            let (width, height) = (readout.0 as f32, readout.1 as f32);
            [r.left as f32 / width, r.top as f32 / height, r.width as f32 / width, r.height as f32 / height]
        };
        self.exposure.wish(Wishes {
            compensation: manual.exposure_compensation,
            // It would run away from an exposure that it did not choose.
            lock: manual.lock_time || manual.lock_gain || manual.exposure_us.is_some() || manual.gain.is_some(),
            touch: meter.map(part),
        });
    }

    /// Hand over what the driver measured in frame `sequence`.
    pub fn submit(&mut self, control: &ControlLoop, sequence: u32, statistics: &[u8]) -> io::Result<()> {
        let (lines, gain_code) = control.applied(sequence);
        self.exposure.submit(sequence, lines as u32, gain_code as u32, statistics)
    }

    /// Give the control loop what the services have decided. After an error they are of no
    /// more use.
    pub fn collect(&mut self, control: &mut ControlLoop) -> io::Result<()> {
        while let Some(decision) = self.exposure.receive()? {
            self.decision = decision;
            control.follow(decision);
        }
        Ok(())
    }

    /// End it, and let our own control go on.
    pub fn fail(self, control: &mut ControlLoop, error: &io::Error) {
        eprintln!("{}: the control service failed: {error}, using our own control", self.name);
        control.unfollow();
    }

    /// Expose a photo as the service wants it, with a sensor mode of this line time. The
    /// light is that of the viewfinder's last frame.
    pub fn photo(&mut self, line_ns: f64) -> io::Result<Decision> {
        let photo = self.exposure.photos(&[None])?.pop().flatten();
        let p = photo.ok_or_else(|| io::Error::other("no exposure for a photo"))?;
        Ok(taken_with(self.decision, p, self.line_ns / line_ns))
    }

    /// Keep the session for the photo that may follow a viewfinder.
    pub fn keep(self) -> Kept {
        let kept = Arc::new(Mutex::new(Some(self)));
        let slot = kept.clone();
        let wait = move || {
            thread::sleep(SAME_APP);
            take(&slot);
        };
        // Without a thread, it ends with the camera's next start.
        let _ = thread::Builder::new().name("parfocal-session".into()).spawn(wait);
        kept
    }
}

/// A session that ends by itself.
pub(crate) type Kept = Arc<Mutex<Option<Session>>>;

pub(crate) fn take(kept: &Kept) -> Option<Session> {
    kept.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// A decision with the exposure of a photo. `scale` is the ratio of the line times.
fn taken_with(last: Decision, p: PhotoExposure, scale: f64) -> Decision {
    let scaled = |lines: u32| (f64::from(lines) * scale).round().max(1.0) as u32;
    let mut light = last.light;
    (light.gain, light.contrast) = (p.safe_gain, p.contrast.max(1.0));
    Decision {
        frame_lines: scaled(p.frame_lines),
        exposure_lines: scaled(p.exposure_lines),
        gain_code: p.gain_code,
        digital_gain_code: p.digital_gain_code,
        gain: p.gain,
        isp_gain: p.isp_gain,
        predictive: 1.0,
        light,
        ..last
    }
}
