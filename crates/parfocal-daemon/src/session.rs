//! Connects the control loop of one stream with the services that the phone's profile names.

use crate::{
    face_service::{FaceService, Faces},
    focus_service::{FocusService, Shot, Taken},
    service::{ExposureService, Held, Lamp, PhotoExposure, Wishes, PHOTO},
    shading_service::{Cells, PhotoShading, ShadingService},
    stream::STEADIEST,
    Part, SAME_APP,
};
use parfocal_3a::{ControlLoop, Decision, FocusState};
use parfocal_discovery::ControlService;
use parfocal_pipeline::{FocusWindows, HardwareIspBackend, RawStatistics};
use parfocal_v4l2::{DmaBuf, Frame, PixelFormat, Rect};
use std::{
    collections::VecDeque,
    io, mem,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    thread,
};

pub(crate) struct Session {
    name: String,
    exposure: ExposureService,
    decision: Decision,
    lamps: Vec<(Decision, Lamp)>,
    line_ns: f64,
    readout: (u32, u32),
    focus: Option<FocusService>,
    windows: Option<FocusWindows>,
    /// Statistics for the focus, until the phase image of their frame is there.
    unsharp: Option<RawStatistics>,
    served: Option<u32>,
    blind: u32,
    shading: Option<ShadingService>,
    cells: VecDeque<(u32, Cells)>,
    gains: VecDeque<(u32, Vec<f32>)>,
    detector: Option<FaceService>,
    faces: Faces,
    crowd: VecDeque<usize>,
}

const RECENT: usize = 8;

/// Samsung's camera shows more of a group after so many pictures with faces.
const CROWD: usize = 11;

/// After this many frames, focus without phase images. Until then they may only be late.
const BLIND: u32 = 10;

/// A lens follows 60 steps a second, and the statistics of every frame in slow motion would keep the
/// processor busy.
fn due(served: Option<u32>, sequence: u32, frame_ns: f64) -> bool {
    served.is_none_or(|last| f64::from(sequence.wrapping_sub(last)) * frame_ns > 16e6)
}

/// One of the services has to be there now, or the stream needs the readout for its frame rate.
pub(crate) fn readouts(services: &[ControlService]) -> Vec<(u32, u32)> {
    services.iter().filter(|s| s.fps.is_some() || s.exposure.exists()).map(|s| s.readout).collect()
}

pub(crate) fn focuses(services: &[ControlService]) -> bool {
    services.iter().filter_map(|s| s.focus.as_ref()).any(|f| f.socket.exists())
}

impl Session {
    /// Call it before the stream starts. `recorded` is the size of the picture if it is for a
    /// recording. `None` means that our own control has to do it.
    pub fn open(
        name: &str,
        services: &[ControlService],
        readout: (u32, u32),
        line_ns: f64,
        recorded: Option<(u32, u32)>,
        control: &mut ControlLoop,
        shading_light: Option<(f32, f32)>,
    ) -> Option<Self> {
        let service = services.iter().find(|s| s.readout == readout && !s.exposure.as_os_str().is_empty())?;
        let video = recorded.is_some();
        let uhd = service.exposure_uhd.as_ref().filter(|_| recorded.is_some_and(|size| size.0 > readout.0));
        let steady = service.exposure_steady.as_ref().filter(|_| recorded == Some(STEADIEST));
        let path = steady.or(uhd).or(service.exposure_video.as_ref().filter(|_| video)).unwrap_or(&service.exposure);
        let own = |path: &Path, e: &io::Error| eprintln!("{name}: {}: {e}, using our own control", path.display());
        let exposure = ExposureService::connect(path, service.hdr).inspect_err(|e| own(path, e)).ok()?;
        eprintln!("{name}: {} decides the exposure", path.display());
        control.share(exposure.halves);
        let decision = control.follow(exposure.first);
        control.settle_again();
        let mut focus = None;
        if let (Some(service), Some((min, max, _))) = (&service.focus, control.lens_range()) {
            let path = service.video.as_ref().filter(|_| video).unwrap_or(&service.socket);
            let connected = FocusService::connect(path, (min, max), service.start).inspect_err(|e| own(path, e));
            if let Ok(mut connected) = connected {
                eprintln!("{name}: {} moves the lens", path.display());
                control.follow_focus(Some(connected.start()), FocusState::Scanning);
                if control.manual().focus_once {
                    connected.set_once(true);
                    connected.trigger();
                }
                let frame_ns = f64::from(decision.frame_lines) * line_ns;
                connected.begin(&Shot { decision, frame_ns, height: readout.1, taken: Taken::default() });
                focus = Some(connected);
            }
        }
        let shading = service.shading.as_ref().zip(shading_light).and_then(|(path, light)| {
            let failed = |e: &io::Error| eprintln!("{name}: {}: {e}, using the tuning's lens shading", path.display());
            let connected = ShadingService::connect(path, readout, light).inspect_err(failed).ok()?;
            eprintln!("{name}: {} corrects the lens shading", path.display());
            Some(connected)
        });
        Some(Self {
            name: name.into(),
            exposure,
            decision,
            lamps: vec![],
            line_ns,
            readout,
            focus,
            windows: None,
            unsharp: None,
            served: None,
            blind: 0,
            shading,
            cells: VecDeque::new(),
            gains: VecDeque::new(),
            detector: None,
            faces: Faces::none(),
            crowd: VecDeque::new(),
        })
    }

    pub fn find_faces(&mut self, services: &[ControlService], pictures: &[DmaBuf], format: PixelFormat) {
        let path = services.iter().find(|s| s.readout == self.readout).and_then(|s| s.faces.as_ref());
        let Some(path) = path else { return };
        match FaceService::connect(path, self.readout, pictures, format) {
            Ok(detector) => {
                eprintln!("{}: {} finds faces", self.name, path.display());
                self.detector = Some(detector);
            }
            Err(e) => eprintln!("{}: {}: {e}, going on without faces", self.name, path.display()),
        }
    }

    pub fn look(&mut self, frame: &Frame, capture: &mut impl HardwareIspBackend) {
        let Some(detector) = self.detector.as_mut().filter(|d| d.wants(frame)) else { return };
        let shown = capture.shown(frame.sequence).map_err(io::Error::other);
        if let Err(e) = shown.and_then(|shown| detector.submit(frame, shown)) {
            self.lose_faces(&e);
        }
    }

    pub fn faces(&self) -> &[Part] {
        &self.faces.found
    }

    pub fn face_count(&self) -> usize {
        self.crowd.iter().copied().min().filter(|_| self.crowd.len() == CROWD).unwrap_or(0)
    }

    pub fn too_close(&self) -> bool {
        self.focus.as_ref().is_some_and(FocusService::too_close)
    }

    fn take_faces(&mut self) {
        let Some(detector) = &mut self.detector else { return };
        match detector.receive() {
            Ok(Some(faces)) => self.spread(faces),
            Ok(None) => {}
            Err(e) => self.lose_faces(&e),
        }
    }

    fn lose_faces(&mut self, error: &io::Error) {
        eprintln!("{}: the face service failed: {error}, going on without faces", self.name);
        self.detector = None;
        self.spread(Faces::none());
    }

    fn spread(&mut self, faces: Faces) {
        self.exposure.faces(&faces.message);
        if let Some(focus) = &mut self.focus {
            focus.faces(&faces.message);
        }
        self.crowd.push_back(faces.found.len());
        if self.crowd.len() > CROWD {
            self.crowd.pop_front();
        }
        self.faces = faces;
    }

    pub fn windows(&self) -> Option<&FocusWindows> {
        self.windows.as_ref()
    }

    pub fn trigger_focus(&mut self) {
        if let Some(focus) = &mut self.focus {
            focus.trigger();
        }
    }

    pub fn focus_rests(&self) -> bool {
        self.focus.as_ref().is_none_or(|focus| focus.state() != FocusState::Scanning)
    }

    pub fn flash(&mut self, always: bool, control: &ControlLoop) -> io::Result<()> {
        let (manual, (time, gain)) = (control.manual(), control.held());
        let no = |why| Err(io::Error::new(io::ErrorKind::Unsupported, why));
        if manual.lock_time || manual.lock_gain {
            return no("the exposure is locked");
        }
        if time.is_some() != gain.is_some() && !control.shares() {
            return no("the control service cannot plan a flash for half an exposure");
        }
        // Android's camera has no automatic flash then either.
        if time.is_some() && !always {
            return no("the exposure time is set by hand");
        }
        if time.is_some_and(|us| us > control.longest_us()) {
            return no("the exposure time is longer than the flash");
        }
        if self.decision.merge.is_some() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the sensor merges exposures"));
        }
        self.lamps.clear();
        self.exposure.flash(always, self.focus.is_some() && manual.focus.is_none())
    }

    #[cfg(test)]
    pub fn answered(&self) -> bool {
        self.exposure.idle() && self.focus.as_ref().is_none_or(|focus| !focus.busy())
    }

    pub fn lamps(&mut self) -> Vec<(Decision, Lamp)> {
        mem::take(&mut self.lamps)
    }

    pub fn focused(&mut self) {
        self.exposure.focused();
    }

    /// The parts of the readout to show, to focus on and to measure the light in. After an error the
    /// session is over.
    pub fn advance(
        &mut self,
        control: &mut ControlLoop,
        capture: &mut impl HardwareIspBackend,
        (shown, meter, light): (Rect, Option<Rect>, Option<Rect>),
    ) -> io::Result<()> {
        self.exposure.look(shown, self.readout);
        self.wish(control, light);
        self.take_faces();
        while let Some(mut decision) = self.exposure.receive()? {
            if let Some(lamp) = self.exposure.lamp.filter(|lamp| lamp.state != 0) {
                let photo = lamp.state == PHOTO;
                decision.light.led = if photo { lamp.share } else { 0.0 };
                self.lamps.push((decision, lamp));
                if photo {
                    continue;
                }
            }
            self.decision = control.follow(decision);
            self.shade(&self.decision.clone(), capture);
        }
        while let Some(statistics) = capture.take_raw_statistics() {
            if control.processing(statistics.sequence).series.is_some() {
                continue;
            }
            if let Some(cells) = self.shading.as_ref().and_then(|_| Cells::of(&statistics.data)) {
                self.cells.push_back((statistics.sequence, cells));
                if self.cells.len() > RECENT {
                    self.cells.pop_front();
                }
            }
            let used = control.applied(statistics.sequence);
            let frame_ns = (used.vblank as f64 + f64::from(self.readout.1)) * self.line_ns;
            if !due(self.served, statistics.sequence, frame_ns) {
                continue;
            }
            self.served = Some(statistics.sequence);
            let (lines, gain_code) = (used.exposure_lines as u32, used.gain_code as u32);
            self.exposure.submit(statistics.sequence, lines, gain_code, &statistics.data)?;
            self.unsharp = Some(statistics);
            self.blind += 1;
        }
        if let Err(e) = self.take_shading() {
            eprintln!("{}: the lens shading service failed: {e}, using the tuning's", self.name);
            self.shading = None;
            self.gains.clear();
        }
        if let Err(e) = self.sharpen(control, capture, (shown, meter)) {
            eprintln!("{}: the focus service failed: {e}, using our own focus", self.name);
            (self.focus, self.windows) = (None, None);
            control.unfollow_focus();
        }
        Ok(())
    }

    fn shade(&mut self, decision: &Decision, capture: &impl HardwareIspBackend) {
        let Some(service) = self.shading.as_mut().filter(|s| !s.busy()) else { return };
        let Some((frame, cells)) = self.cells.iter().find(|(frame, _)| *frame == decision.sequence) else { return };
        let light = decision.light;
        if let Some(mesh) = capture.shading_mesh(light.lux, light.temperature_k) {
            service.submit(*frame, light.lux, cells, &mesh);
        }
    }

    fn take_shading(&mut self) -> io::Result<()> {
        let Some(service) = &mut self.shading else { return Ok(()) };
        while let Some(corrected) = service.receive()? {
            self.gains.push_back(corrected);
            if self.gains.len() > RECENT {
                self.gains.pop_front();
            }
        }
        Ok(())
    }

    /// For a decision that was made from this frame. The service can have left out some frames.
    pub fn shading_gains(&self, frame: u32) -> Option<&[f32]> {
        self.gains.iter().rev().find(|(from, _)| *from <= frame).map(|(_, gains)| &gains[..])
    }

    pub fn photo_shading(&self) -> Option<PhotoShading> {
        Some(self.shading.as_ref()?.photo(&self.cells.back()?.1))
    }

    fn sharpen(
        &mut self,
        control: &mut ControlLoop,
        capture: &mut impl HardwareIspBackend,
        (shown, meter): (Rect, Option<Rect>),
    ) -> io::Result<()> {
        let Some(focus) = &mut self.focus else { return Ok(()) };
        let whole = Rect { left: 0, top: 0, width: self.readout.0, height: self.readout.1 };
        // The shape of the picture is not a zoom.
        let zoomed = shown.width < whole.width && shown.height < whole.height;
        focus.look(if zoomed { shown } else { whole }, meter);
        focus.set_once(control.manual().focus_once);
        while let Some(moved) = focus.receive()? {
            control.follow_focus(moved.lens, moved.state);
            self.windows = Some(moved.windows);
        }
        if control.manual().focus.is_some() || focus.busy() {
            return Ok(());
        }
        let Some(statistics) = self.unsharp.take() else { return Ok(()) };
        let phase = capture.take_phase(statistics.sequence).map_err(io::Error::other)?;
        if phase.is_some() {
            self.blind = 0;
        } else if capture.has_phase() && self.blind < BLIND {
            self.unsharp = Some(statistics);
            return Ok(());
        }
        let used = control.applied(statistics.sequence);
        let lines = used.vblank as f64 + f64::from(self.readout.1);
        let taken = Taken {
            number: statistics.sequence,
            exposure_lines: used.exposure_lines as u32,
            gain_code: used.gain_code as u32,
            lens: control.lens().unwrap_or((-1.0, 0)),
        };
        let shot = Shot { decision: self.decision, frame_ns: lines * self.line_ns, height: self.readout.1, taken };
        focus.submit(&shot, &statistics.data, phase)
    }

    fn wish(&mut self, control: &mut ControlLoop, light: Option<Rect>) {
        let (width, height) = (self.readout.0 as f32, self.readout.1 as f32);
        let part =
            |r: Rect| [r.left as f32 / width, r.top as f32 / height, r.width as f32 / width, r.height as f32 / height];
        let manual = control.manual();
        let held = match control.held() {
            (Some(us), None) if control.shares() => Held::Time((us.min(control.longest_us()) * 1000.0) as u64),
            (None, Some(gain)) if control.shares() => Held::Gain(gain),
            _ => Held::Neither,
        };
        let touch = light.map(part);
        let before = self.exposure.touched();
        let set = (manual.exposure_us.is_some(), manual.gain.is_some());
        self.exposure.wish(Wishes {
            compensation: manual.exposure_compensation,
            // The service would run away from an exposure that it did not choose.
            lock: (manual.lock_time || set.0) && (manual.lock_gain || set.1)
                || held == Held::Neither && (manual.lock_time || manual.lock_gain || set.0 || set.1),
            flat: manual.flat,
            metering: manual.metering,
            touch,
            held,
        });
        if before != touch {
            control.touched(self.served);
        }
    }

    pub fn fail(self, control: &mut ControlLoop, error: &io::Error) {
        eprintln!("{}: the control service failed: {error}, using our own control", self.name);
        control.unfollow();
        control.unfollow_focus();
    }

    /// For a sensor mode of this line time. The light is that of the viewfinder's last frame.
    pub fn photo(&mut self, line_ns: f64, control: &mut ControlLoop) -> io::Result<()> {
        control.share(self.exposure.halves);
        let d = &self.decision;
        let photo = match control.held() {
            (Some(_), Some(_)) => PhotoExposure {
                frame_lines: d.frame_lines,
                exposure_lines: d.exposure_lines,
                gain_code: d.gain_code,
                digital_gain_code: d.digital_gain_code,
                gain: d.gain,
                isp_gain: d.isp_gain,
                safe_gain: d.light.gain,
                contrast: d.light.contrast,
            },
            _ => self.photos(&[None])?[0],
        };
        control.follow(taken_with(self.decision, photo, self.line_ns / line_ns));
        Ok(())
    }

    pub fn series(&mut self, stops: &[f32]) -> io::Result<Vec<Decision>> {
        if self.decision.merge.is_some() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the sensor merges exposures"));
        }
        let photos = self.photos(&stops.iter().copied().map(Some).collect::<Vec<_>>())?;
        Ok(photos.into_iter().map(|p| taken_with(self.decision, p, 1.0)).collect())
    }

    fn photos(&mut self, stops: &[Option<f32>]) -> io::Result<Vec<PhotoExposure>> {
        let photos: Option<Vec<_>> = self.exposure.photos(stops)?.into_iter().collect();
        photos.ok_or_else(|| io::Error::other("no exposure for a photo"))
    }

    pub fn decision(&self) -> &Decision {
        &self.decision
    }

    pub fn keep(mut self) -> Kept {
        // The detector holds the memory of the stream's pictures.
        self.detector = None;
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

pub(crate) type Kept = Arc<Mutex<Option<Session>>>;

pub(crate) fn take(kept: &Kept) -> Option<Session> {
    kept.lock().unwrap_or_else(PoisonError::into_inner).take()
}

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
        merge: None,
        ..last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        face_service::tests::answer as faces_at,
        focus_service::tests::answer as moved,
        service::{
            tests::{greeting, serve},
            Fields,
        },
    };
    use parfocal_3a::{SensorRange, Tuning};
    use parfocal_discovery::FocusSocket;
    use parfocal_softisp::{output_format, NV12};
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        time::{Duration, Instant},
    };

    #[test]
    fn services_get_at_most_60_frames_a_second() {
        for (fps, expected) in [(30.0, 1), (60.0, 1), (119.79, 2), (239.52, 4)] {
            let (mut last, mut frames) = (None, vec![]);
            for sequence in 0..40 {
                if due(last, sequence, 1e9 / fps) {
                    last = Some(sequence);
                    frames.push(sequence);
                }
            }
            assert!(frames.windows(2).all(|w| w[1] - w[0] == expected), "{fps}: {frames:?}");
        }
        // The driver counts from 0 again after a restart.
        assert!(due(Some(500), 0, 4e6));
    }

    fn expect_faces(client: &mut UnixStream) {
        for face in [[1, 1, 900, 1000, 700, 800, 900], [0; 7]] {
            let mut message = [0; 500];
            client.read_exact(&mut message).unwrap();
            let long = |at| Fields(&message).long(at);
            assert_eq!((&message[..4], [12, 16, 20, 24, 28, 32, 36].map(long)), (&b"A3D3"[..], face));
        }
    }

    #[test]
    fn faces_reach_the_other_services_and_go_when_the_detector_does() {
        let (exposure, one) = serve("faces-exposure", |mut client| {
            client.write_all(&greeting()).unwrap();
            expect_faces(&mut client);
        });
        let (socket, two) = serve("faces-focus", |mut client| {
            client.write_all(&[&b"A3H3"[..], &[0; 92]].concat()).unwrap();
            for i in 1..=3 {
                client.read_exact(&mut [0; 1064]).unwrap();
                client.write_all(&moved(i, 365, 251, 1)).unwrap();
            }
            expect_faces(&mut client);
        });
        let (faces, three) = serve("faces-detector", |mut client| {
            client.read_exact(&mut [0; 52 + 320 * 240]).unwrap();
            client.write_all(&faces_at(5, &[[1000, 700, 800, 900]])).unwrap();
        });
        let service = |faces| ControlService {
            readout: (4624, 3468),
            fps: None,
            sizes: vec![],
            exposure: exposure.clone(),
            exposure_video: None,
            exposure_uhd: None,
            exposure_steady: None,
            hdr: false,
            focus: Some(FocusSocket { socket: socket.clone(), video: None, start: (365, 251) }),
            shading: None,
            faces: Some(faces),
        };
        let range = SensorRange {
            height: 3468,
            line_ns: 9481.0,
            min_exposure_lines: 1,
            exposure_margin: 4,
            vblank: (32, 60_000),
            gain_code: (32, 1024),
            exposure_step: 1,
            vblank_step: 1,
            gain_step: 1,
            digital_gain: Some((256, 4095)),
            focus: Some((187, 759, 251)),
        };
        let tuning = Tuning::parse(include_str!("../../../data/tuning/samsung,s5kgw1p.toml")).unwrap();
        let mut control = ControlLoop::new(range, Some(&tuning), (33.3e6, 66.6e6), None).unwrap();
        let services = [service(faces)];
        let mut session =
            Session::open("test", &services, (4624, 3468), range.line_ns, None, &mut control, None).unwrap();
        assert!(session.focus.is_some());
        let format = output_format(1440, 1080, NV12).unwrap();
        session.find_faces(&[service("/nowhere".into())], &[], format);
        assert!(session.detector.is_none());
        session.find_faces(&services, &[], format);
        session.detector.as_mut().unwrap().ask(5);
        let wait = |session: &mut Session, there: bool| {
            let begin = Instant::now();
            while session.faces.found.is_empty() == there || session.detector.is_some() != there {
                assert!(begin.elapsed() < Duration::from_secs(5));
                session.take_faces();
                thread::sleep(Duration::from_millis(1));
            }
        };
        wait(&mut session, true);
        three.join().unwrap();
        session.detector.as_mut().unwrap().ask(6);
        wait(&mut session, false);
        one.join().unwrap();
        two.join().unwrap();
        let mut see = |faces: usize, times: usize| {
            (0..times).for_each(|_| session.spread(Faces { message: vec![], found: vec![[0.0; 4]; faces] }));
            session.face_count()
        };
        assert_eq!((see(3, CROWD - 1), see(2, 1), see(3, CROWD), see(0, 1)), (0, 2, 3, 0));
    }
}
