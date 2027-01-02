use super::{Command, Requests};
use crate::{flash::usable, photos::name_of, pw, stream::PHOTO_US, CameraDescription, Part, Picture, Status};
use parfocal_3a::{Manual, Metering, Touch};
use parfocal_discovery::Facing;
use std::{borrow::Cow, collections::HashMap};
use zbus::{
    fdo::{self, Error::InvalidArgs},
    object_server::{Interface, SignalEmitter},
    zvariant::Value,
};

type Gains = (f64, f64, f64);
type Mode = (String, u32, u32, u32, u32);
type Face = (f64, f64, f64, f64);

pub(super) struct Camera {
    pub incarnation: u64,
    pub description: CameraDescription,
    pub running: bool,
    pub collecting: bool,
    /// Not there yet while a stream starts.
    pub status: Option<Status>,
    pub requests: Requests,
    pub manual: Manual,
}

/// Left, top, width and height, where the whole is 1 by 1. Four zeros stand for none.
fn part(part: [f64; 4]) -> fdo::Result<Option<Part>> {
    let [left, top, width, height] = part;
    let inside = |start: f64, length: f64| start >= 0.0 && length > 0.0 && start + length <= 1.0 + 1e-6;
    match part {
        [0.0, 0.0, 0.0, 0.0] => Ok(None),
        _ if inside(left, width) && inside(top, height) => Ok(Some(part)),
        _ => Err(InvalidArgs("expected left, top, width and height within 0 to 1".into())),
    }
}

const METERING: [(&str, Metering); 4] =
    [("auto", Metering::Auto), ("matrix", Metering::Matrix), ("centre", Metering::Centre), ("spot", Metering::Spot)];

fn gains(rgb: Option<[f32; 3]>) -> Gains {
    let [r, g, b] = rgb.unwrap_or_default().map(f64::from);
    (r, g, b)
}

impl Camera {
    fn apply(&mut self, manual: Manual) -> fdo::Result<()> {
        if manual != self.manual {
            self.requests.send(Command::Set(self.id().into(), self.incarnation, manual))?;
            self.manual = manual;
        }
        Ok(())
    }

    pub async fn update(
        &mut self,
        running: bool,
        status: Option<Status>,
        emitter: &SignalEmitter<'_>,
    ) -> zbus::Result<()> {
        let (active, exposure, gain, balance, focus) =
            (self.active(), self.exposure_time(), self.gain(), self.white_balance(), self.focus_position());
        let (state, temperature) = (self.focus_state(), self.temperature());
        let touch = self.touch_state();
        let (index, close) = (self.light_index(), self.too_close());
        let (count, faces) = (self.face_count(), self.faces());
        (self.running, self.status) = (running, status);
        let mut changed = HashMap::new();
        if self.active() != active {
            changed.insert("Active", Value::from(self.active()));
        }
        if self.exposure_time() != exposure {
            changed.insert("ExposureTime", Value::from(self.exposure_time()));
        }
        if self.gain() != gain {
            changed.insert("Gain", Value::from(self.gain()));
        }
        if self.white_balance() != balance {
            changed.insert("WhiteBalance", Value::from(self.white_balance()));
        }
        if self.focus_position() != focus {
            changed.insert("FocusPosition", Value::from(self.focus_position()));
        }
        if self.focus_state() != state {
            changed.insert("FocusState", Value::from(self.focus_state()));
        }
        if self.temperature() != temperature {
            changed.insert("Temperature", Value::from(self.temperature()));
        }
        if self.light_index() != index {
            changed.insert("LightIndex", Value::from(self.light_index()));
        }
        if self.touch_state() != touch {
            changed.insert("TouchState", Value::from(self.touch_state()));
        }
        if self.too_close() != close {
            changed.insert("TooClose", Value::from(self.too_close()));
        }
        if self.face_count() != count {
            changed.insert("FaceCount", Value::from(self.face_count()));
        }
        if self.faces() != faces {
            changed.insert("Faces", Value::from(self.faces()));
        }
        if !changed.is_empty() {
            fdo::Properties::properties_changed(emitter, Self::name(), changed, Cow::Borrowed(&[])).await?;
        }
        Ok(())
    }
}

#[zbus::interface(name = "local.parfocal.Parfocal1.Camera")]
impl Camera {
    #[zbus(property(emits_changed_signal = "const"))]
    fn id(&self) -> &str {
        &self.description.id
    }

    #[zbus(property(emits_changed_signal = "const"), name = "Name")]
    fn label(&self) -> &str {
        &self.description.name
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn node_name(&self) -> String {
        pw::node_name(self.id())
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn facing(&self) -> &str {
        match self.description.facing {
            Some(Facing::Front) => "front",
            Some(Facing::Back) => "back",
            Some(Facing::External) => "external",
            None => "unknown",
        }
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn rotation(&self) -> i32 {
        self.description.rotation.map_or(-1, |r| r as i32)
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn modes(&self) -> Vec<Mode> {
        self.description
            .modes
            .iter()
            .map(|m| (m.format.fourcc.to_string(), m.format.width, m.format.height, m.fps.0, m.fps.1))
            .collect()
    }

    /// Whether photos with flash are possible: needs an LED and a service that plans the exposure.
    #[zbus(property(emits_changed_signal = "false"))]
    fn flash(&self) -> bool {
        self.description.flash.as_deref().is_some_and(usable)
    }

    /// Whether the sensor can merge several exposures for recordings, see `PrepareVideo`.
    #[zbus(property(emits_changed_signal = "const"))]
    fn hdr_video(&self) -> bool {
        self.description.hdr_video
    }

    /// From the start of a stream on, before its first picture.
    #[zbus(property)]
    fn active(&self) -> bool {
        self.running
    }

    #[zbus(property)]
    fn collecting(&self) -> bool {
        self.collecting
    }

    #[zbus(property)]
    fn exposure_time(&self) -> f64 {
        self.status.map_or(0.0, |s| s.exposure_us)
    }

    #[zbus(property)]
    fn gain(&self) -> f64 {
        self.status.map_or(0.0, |s| f64::from(s.gain))
    }

    #[zbus(property)]
    fn white_balance(&self) -> Gains {
        gains(self.status.map(|s| s.white_balance))
    }

    #[zbus(property)]
    fn focus_position(&self) -> i32 {
        self.status.and_then(|s| s.focus).unwrap_or(-1)
    }

    /// `scanning`, `focused` or `failed`, and empty while nothing focuses.
    #[zbus(property)]
    fn focus_state(&self) -> &'static str {
        self.status.and_then(|s| s.focus_state).map_or("", name_of)
    }

    /// The colour of the light in kelvin, 0 if no control service says it.
    #[zbus(property)]
    fn temperature(&self) -> f64 {
        self.status.and_then(|s| s.temperature_k).map_or(0.0, f64::from)
    }

    /// Android's measure of the light, higher in the dark.
    #[zbus(property)]
    fn light_index(&self) -> f64 {
        self.status.map_or(0.0, |s| s.light_index.into())
    }

    /// The exposure for the part of `FocusOn`: `converging`, `done` or `changed`, when the scene there
    /// is another one. `none` without such a part, or if the control service does not say it.
    #[zbus(property)]
    fn touch_state(&self) -> &'static str {
        match self.status.map_or(Touch::None, |s| s.touch) {
            Touch::None => "none",
            Touch::Converging => "converging",
            Touch::Done => "done",
            Touch::Changed => "changed",
        }
    }

    /// The subject is nearer than the lens can focus, if a control service measures that.
    #[zbus(property)]
    fn too_close(&self) -> bool {
        self.status.is_some_and(|s| s.too_close)
    }

    /// Faces that each of the last pictures had at least.
    #[zbus(property)]
    fn face_count(&self) -> u32 {
        self.status.map_or(0, |s| s.face_count as u32)
    }

    /// Left, top, width and height of each face as parts of the picture that the stream shows.
    #[zbus(property)]
    fn faces(&self) -> Vec<Face> {
        let faces = self.status.into_iter().flat_map(|s| s.faces).flatten();
        faces.map(|[left, top, width, height]| (left, top, width, height)).collect()
    }

    #[zbus(property)]
    fn manual_exposure_time(&self) -> u32 {
        self.manual.exposure_us.unwrap_or_default()
    }

    #[zbus(property)]
    fn set_manual_exposure_time(&mut self, us: u32) -> fdo::Result<()> {
        if us > PHOTO_US {
            return Err(InvalidArgs("expected 0 (auto) or 1 to 10000000 microseconds".into()));
        }
        self.apply(Manual { exposure_us: (us != 0).then_some(us), ..self.manual })
    }

    #[zbus(property)]
    fn manual_gain(&self) -> f64 {
        f64::from(self.manual.gain.unwrap_or_default())
    }

    #[zbus(property)]
    fn set_manual_gain(&mut self, gain: f64) -> fdo::Result<()> {
        if gain != 0.0 && !(1.0..=256.0).contains(&gain) {
            return Err(InvalidArgs("expected 0 (auto) or gain from 1 to 256".into()));
        }
        self.apply(Manual { gain: (gain != 0.0).then_some(gain as f32), ..self.manual })
    }

    #[zbus(property)]
    fn exposure_compensation(&self) -> f64 {
        self.manual.exposure_compensation.into()
    }

    #[zbus(property)]
    fn set_exposure_compensation(&mut self, stops: f64) -> fdo::Result<()> {
        if !(-3.0..=3.0).contains(&stops) {
            return Err(InvalidArgs("expected -3 to 3 stops".into()));
        }
        self.apply(Manual { exposure_compensation: stops as f32, ..self.manual })
    }

    /// `ExposureCompensation` still counts if a control service decides.
    #[zbus(property)]
    fn exposure_locked(&self) -> bool {
        self.manual.lock_time
    }

    #[zbus(property)]
    fn set_exposure_locked(&mut self, on: bool) -> fdo::Result<()> {
        self.apply(Manual { lock_time: on, lock_gain: on, ..self.manual })
    }

    #[zbus(property)]
    fn white_balance_locked(&self) -> bool {
        self.manual.lock_white
    }

    #[zbus(property)]
    fn set_white_balance_locked(&mut self, on: bool) -> fdo::Result<()> {
        self.apply(Manual { lock_white: on, ..self.manual })
    }

    /// `auto`, `matrix`, `centre` or `spot`. Needs a control service that knows it.
    #[zbus(property)]
    fn metering(&self) -> &'static str {
        METERING.iter().find(|(_, metering)| *metering == self.manual.metering).map_or("auto", |(name, _)| name)
    }

    #[zbus(property)]
    fn set_metering(&mut self, name: &str) -> fdo::Result<()> {
        let found = METERING.iter().find(|(known, _)| *known == name);
        let &(_, metering) = found.ok_or_else(|| InvalidArgs("expected auto, matrix, centre or spot".into()))?;
        self.apply(Manual { metering, ..self.manual })
    }

    #[zbus(property)]
    fn manual_white_balance(&self) -> Gains {
        gains(self.manual.white_balance)
    }

    #[zbus(property)]
    fn set_manual_white_balance(&mut self, rgb: &Value<'_>) -> fdo::Result<()> {
        // Check the whole signature before converting the structure to a tuple.
        if rgb.value_signature() != <Gains as zbus::zvariant::Type>::SIGNATURE {
            return Err(InvalidArgs("expected an RGB triple of doubles".into()));
        }
        let (r, g, b) = Gains::try_from(rgb).map_err(|e| InvalidArgs(e.to_string()))?;
        let gains = [r, g, b];
        let white_balance = if gains == [0.0; 3] {
            None
        } else if gains.iter().all(|v| (0.1..=8.0).contains(v)) {
            Some(gains.map(|v| v as f32))
        } else {
            return Err(InvalidArgs("expected three zeros (auto) or RGB gains from 0.1 to 8".into()));
        };
        self.apply(Manual { white_balance, ..self.manual })
    }

    /// Factors for red and blue on top of the automatic white balance, for a scene that an app recognised.
    #[zbus(property)]
    fn white_balance_shift(&self) -> (f64, f64) {
        self.manual.white_shift.map_or((1.0, 1.0), |[red, blue]| (red.into(), blue.into()))
    }

    #[zbus(property)]
    fn set_white_balance_shift(&mut self, shift: (f64, f64)) -> fdo::Result<()> {
        let (red, blue) = shift;
        if ![red, blue].iter().all(|v| (0.9..=1.1).contains(v)) {
            return Err(InvalidArgs("expected two factors from 0.9 to 1.1".into()));
        }
        let white_shift = ((red, blue) != (1.0, 1.0)).then_some([red as f32, blue as f32]);
        self.apply(Manual { white_shift, ..self.manual })
    }

    #[zbus(property)]
    fn manual_focus_position(&self) -> i32 {
        self.manual.focus.unwrap_or(-1)
    }

    #[zbus(property)]
    fn set_manual_focus_position(&mut self, position: i32) -> fdo::Result<()> {
        if !(-1..=65535).contains(&position) {
            return Err(InvalidArgs("expected -1 (auto) or focus position from 0 to 65535".into()));
        }
        if position >= 0 && self.status.is_some() && self.focus_position() < 0 {
            return Err(fdo::Error::NotSupported("fixed focus".into()));
        }
        self.apply(Manual { focus: (position >= 0).then_some(position), ..self.manual })
    }

    #[zbus(signal)]
    pub async fn failed(emitter: &SignalEmitter<'_>, reason: &str) -> zbus::Result<()>;

    /// Digital zoom to this part. It ends with four zeros, or when the stream was off for two seconds.
    fn show(&self, left: f64, top: f64, width: f64, height: f64) -> fdo::Result<()> {
        let part = part([left, top, width, height])?;
        self.requests.send(Command::Show(self.id().into(), self.incarnation, part))
    }

    /// Focus on this part of the picture, as it is without zoom, and measure the light there. It ends like `Show`.
    fn focus_on(&self, left: f64, top: f64, width: f64, height: f64) -> fdo::Result<()> {
        let part = part([left, top, width, height])?;
        self.requests.send(Command::FocusOn(self.id().into(), self.incarnation, part))
    }

    /// Measure the light in this part instead of that of `FocusOn`, until the next `FocusOn` or four
    /// zeros. Without a control service for the exposure this does nothing.
    fn meter_on(&self, left: f64, top: f64, width: f64, height: f64) -> fdo::Result<()> {
        let part = part([left, top, width, height])?;
        self.requests.send(Command::MeterOn(self.id().into(), self.incarnation, part))
    }

    /// With `hdr`, the sensor merges several exposures in streams of 1920x1088, 1280x736 and 1536x1440
    /// at 30 frames per second. A running stream starts over. It ends when the stream was off for two
    /// seconds.
    fn prepare_video(&self, hdr: bool) -> fdo::Result<()> {
        if hdr && !self.description.hdr_video {
            return Err(fdo::Error::NotSupported("this camera cannot merge exposures".into()));
        }
        self.requests.send(Command::PrepareVideo(self.id().into(), self.incarnation, hdr))
    }

    /// For the newest pictures: start of the readout in CLOCK_MONOTONIC nanoseconds, and exposure time
    /// in microseconds, which ends at that start for the first line.
    async fn exposures(&self) -> fdo::Result<Vec<(i64, u32)>> {
        Ok(self.pictures().await?.into_iter().map(|(time, us, _)| (time, us)).collect())
    }

    /// The same with the digital zoom of each picture, from 1.
    async fn pictures(&self) -> fdo::Result<Vec<Picture>> {
        let (tx, rx) = async_channel::bounded(1);
        self.requests.send(Command::Pictures(self.id().into(), self.incarnation, tx))?;
        rx.recv().await.map_err(|_| fdo::Error::Failed("the camera is gone".into()))
    }

    fn trigger_autofocus(&self) -> fdo::Result<()> {
        if self.status.is_none() {
            return Err(fdo::Error::Failed("camera is idle".into()));
        }
        if self.focus_position() < 0 {
            return Err(fdo::Error::NotSupported("fixed focus".into()));
        }
        if self.manual.focus.is_some() {
            return Err(fdo::Error::Failed("return focus to automatic first".into()));
        }
        self.requests.send(Command::Focus(self.id().into(), self.incarnation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixDatagram, sync::mpsc};

    #[test]
    fn manual_controls_validate_before_queueing() {
        let (commands, rx) = mpsc::sync_channel(18);
        let (wake, _reader) = UnixDatagram::pair().unwrap();
        let mut camera = Camera {
            incarnation: 1,
            description: super::super::tests::description(),
            running: false,
            collecting: false,
            status: None,
            requests: Requests { commands, wake: wake.into() },
            manual: Manual::default(),
        };
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -4.0, 257.0] {
            assert!(camera.set_manual_gain(bad).is_err());
            assert!(camera.set_exposure_compensation(bad).is_err());
            assert!(camera.set_manual_white_balance(&(1.0, bad, 1.0).into()).is_err());
            assert!(camera.set_white_balance_shift((1.0, bad)).is_err());
        }
        for bad in [[f64::NAN; 4], [0.5, 0.0, 0.6, 1.0], [-0.1, 0.0, 0.5, 0.5], [0.5, 0.5, 0.0, 0.5]] {
            assert!(part(bad).is_err(), "{bad:?}");
        }
        assert_eq!(part([0.0; 4]).unwrap(), None);
        assert_eq!(part([0.25, 0.25, 0.75, 0.5]).unwrap(), Some([0.25, 0.25, 0.75, 0.5]));
        assert!(camera.set_manual_gain(0.5).is_err());
        assert!(camera.set_exposure_compensation(3.1).is_err());
        assert!(camera.set_manual_white_balance(&(0.0, 0.0, 1.0).into()).is_err());
        assert!(camera.set_manual_exposure_time(PHOTO_US + 1).is_err());
        assert!(camera.set_manual_focus_position(-2).is_err());
        assert!(camera.set_manual_focus_position(65536).is_err());
        assert!(camera.set_metering("Spot").is_err());
        assert_eq!(camera.manual, Manual::default());
        assert!(camera.prepare_video(true).is_err());
        assert!(rx.try_recv().is_err());

        camera.set_manual_exposure_time(PHOTO_US).unwrap();
        camera.set_manual_gain(256.0).unwrap();
        camera.set_exposure_compensation(-3.0).unwrap();
        camera.set_manual_white_balance(&(0.1, 1.0, 8.0).into()).unwrap();
        camera.set_white_balance_shift((1.1, 0.9)).unwrap();
        camera.set_manual_focus_position(0).unwrap();
        camera.set_metering("centre").unwrap();
        camera.set_exposure_locked(true).unwrap();
        camera.set_white_balance_locked(true).unwrap();
        assert_eq!(camera.metering(), "centre");
        assert_eq!(
            camera.manual,
            Manual {
                exposure_us: Some(PHOTO_US),
                gain: Some(256.0),
                exposure_compensation: -3.0,
                white_balance: Some([0.1, 1.0, 8.0]),
                white_shift: Some([1.1, 0.9]),
                focus: Some(0),
                metering: Metering::Centre,
                lock_time: true,
                lock_gain: true,
                lock_white: true,
                ..Default::default()
            }
        );
        camera.set_manual_exposure_time(0).unwrap();
        camera.set_manual_gain(0.0).unwrap();
        camera.set_manual_white_balance(&(0.0, 0.0, 0.0).into()).unwrap();
        camera.set_white_balance_shift((1.0, 1.0)).unwrap();
        camera.set_manual_focus_position(-1).unwrap();
        camera.set_exposure_compensation(0.0).unwrap();
        camera.set_metering("auto").unwrap();
        camera.set_exposure_locked(false).unwrap();
        camera.set_white_balance_locked(false).unwrap();
        assert_eq!(camera.manual, Manual::default());
    }
}
