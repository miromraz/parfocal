use super::{Command, Requests};
use crate::{photos::name_of, Flash, Order, Part, Photo, RawFrame, RawFrames};
use parfocal_pipeline::{choice::Wish, developer::Kind};
use std::{
    collections::HashMap,
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
};
use zbus::{
    fdo,
    zvariant::{Fd, Value},
};

const MOST: u32 = 16;

type Facts = HashMap<&'static str, Value<'static>>;

/// An object of its own, because one that waits for a photo cannot change its properties.
pub(super) struct Photos {
    pub id: String,
    pub incarnation: u64,
    pub requests: Requests,
}

#[zbus::interface(name = "local.parfocal.Parfocal1.Photos")]
impl Photos {
    /// Keep raw frames ready until the stream was off for two seconds. They take about 200 MB. Without
    /// this, the first photo restarts the stream.
    ///
    /// `Mode`: `auto`, `hdr`, `plain` (never high dynamic range) or `night` (100 MB more).
    /// `Raws`: how many raw frames `Borrow` can lend, up to 16.
    fn prepare(&self, options: HashMap<String, Value<'_>>) -> fdo::Result<()> {
        let (mut mode, mut raws) = (Wish::Automatic, 0);
        for (name, value) in &options {
            match (&name[..], value) {
                ("Mode", Value::Str(kind)) if kind == "auto" => mode = Wish::Automatic,
                ("Mode", Value::Str(kind)) if kind == "hdr" => mode = Wish::HighDynamicRange,
                ("Mode", Value::Str(kind)) if kind == "plain" => mode = Wish::Plain,
                ("Mode", Value::Str(kind)) if kind == "night" => mode = Wish::Night,
                ("Raws", Value::U32(count @ ..=MOST)) => raws = *count,
                _ => return Err(fdo::Error::InvalidArgs(format!("unknown option {name}: {value}"))),
            };
        }
        self.requests.send(Command::Prepare(self.id.clone(), self.incarnation, mode, raws))
    }

    /// Lend up to `count` of the newest raw frames as DMA-BUFs, oldest first, after `Prepare` with
    /// `Raws`. The first descriptor is the loan: the sensor gets the buffers back when it is closed.
    async fn borrow(&self, count: u32) -> fdo::Result<(Fd<'static>, Vec<(Fd<'static>, Facts)>)> {
        let (tx, rx) = async_channel::bounded(1);
        let reply = Box::new(move |raws| drop(tx.try_send(raws)));
        self.requests.send(Command::Raws(self.id.clone(), self.incarnation, count.clamp(1, MOST), reply))?;
        let RawFrames { frames, lease } = rx.recv().await.unwrap_or_else(|_| Err(gone())).map_err(failure)?;
        Ok((lease.into(), frames.into_iter().map(lent).collect()))
    }

    /// Take the next frames with these exposures in microseconds and gains of the sensor, one each,
    /// with up to 255 different ones. `Borrow` then gives only those, oldest first, and waits for
    /// them. A frame can have another exposure than asked for, so compare its facts. The stream shows
    /// none of them. An empty list ends a series, and so do ten seconds without `Borrow`.
    fn expose(&self, frames: Vec<(f64, f64)>) -> fdo::Result<()> {
        let good = |&(us, gain): &(f64, f64)| {
            let gain = gain as f32;
            us.is_finite() && us > 0.0 && gain.is_finite() && gain > 0.0
        };
        let different = (0..frames.len()).filter(|i| !frames[..*i].contains(&frames[*i]));
        if frames.len() > 512 || !frames.iter().all(good) || different.count() > u8::MAX.into() {
            return Err(fdo::Error::InvalidArgs("no exposures for frames".into()));
        }
        self.requests.send(Command::Expose(self.id.clone(), self.incarnation, frames))
    }

    /// Show the picture without a tone curve, as dark as the frames of a photo, until the program
    /// closes the socket. This is for all viewers and needs a control service that can do it.
    /// Each message there: the frame's number as in the picture's header (`u32`), then as `f32` the
    /// exposure in milliseconds times the gain of the sensor, the gain that the picture has besides,
    /// and the 16 `Notes` that `Borrow` has, too.
    fn leave_tones(&self) -> fdo::Result<Fd<'static>> {
        let pair = || {
            let (ours, theirs) = UnixStream::pair()?;
            ours.set_nonblocking(true)?;
            Ok((ours, theirs))
        };
        let (ours, theirs) = pair().map_err(failure)?;
        self.requests.send(Command::LeaveTones(self.id.clone(), self.incarnation, ours))?;
        Ok(OwnedFd::from(theirs).into())
    }

    /// Take a photo of this moment. Returns NV12 data without padding and facts about it.
    ///
    /// `Full` (boolean): all pixels of a sensor that has four of them for each colour filter. The
    /// stream pauses. In little light it is a normal photo, with the fact `Enlarged`.
    ///
    /// `Burst` (boolean): one frame, at least three after that of the call before. Up to 16 calls can
    /// wait. To end a burst, stop calling and drop the photos with a later `Timestamp`.
    ///
    /// `Flash`: `on`, `auto` or `off`. The service first looks at the light for about two seconds. The
    /// fact `Flash` says whether the photo was lit. A burst has no flash. With an exposure time by hand
    /// `auto` is `off`.
    ///
    /// `Raw` (boolean, beside `Full`): the frame as the sensor sent it, a DMA-BUF that belongs to the
    /// caller, with the facts that `Borrow` has.
    ///
    /// The fact `Faces` has left, top, width and height of each, as fractions of the photo.
    async fn take(&self, options: HashMap<String, Value<'_>>) -> fdo::Result<(Fd<'static>, Facts)> {
        let (mut order, mut flash, mut raw) = (Order::Normal, Flash::Off, false);
        for (name, value) in &options {
            match (&name[..], value) {
                ("Full" | "Burst", Value::Bool(false)) => {}
                ("Full", Value::Bool(true)) if order == Order::Normal => order = Order::Full,
                ("Burst", Value::Bool(true)) if order == Order::Normal => order = Order::Burst,
                ("Raw", Value::Bool(wanted)) => raw = *wanted,
                ("Flash", Value::Str(when)) if when == "off" => flash = Flash::Off,
                ("Flash", Value::Str(when)) if when == "auto" => flash = Flash::Auto,
                ("Flash", Value::Str(when)) if when == "on" => flash = Flash::On,
                _ => return Err(fdo::Error::InvalidArgs(format!("unknown option {name}: {value}"))),
            }
        }
        if order == Order::Burst && flash != Flash::Off {
            return Err(fdo::Error::InvalidArgs("a burst has no flash".into()));
        }
        if raw {
            if order != Order::Full || flash != Flash::Off {
                return Err(fdo::Error::InvalidArgs("raw is only for all pixels without flash".into()));
            }
            let (tx, rx) = async_channel::bounded(1);
            let reply = Box::new(move |frame| drop(tx.try_send(frame)));
            self.requests.send(Command::Raw(self.id.clone(), self.incarnation, reply))?;
            return Ok(lent(rx.recv().await.unwrap_or_else(|_| Err(gone())).map_err(failure)?));
        }
        let (tx, rx) = async_channel::bounded(1);
        let reply = Box::new(move |photo| drop(tx.try_send(photo)));
        self.requests.send(Command::Photo(self.id.clone(), self.incarnation, order, flash, reply))?;
        let photo = rx.recv().await.unwrap_or_else(|_| Err(gone()));
        let photo = photo.map_err(failure)?;
        let Photo { picture, format, shown, exposure_us, gain, frames, kind, .. } = photo;
        let facts = HashMap::from([
            ("Width", format.width.into()),
            ("Height", format.height.into()),
            ("Shown", (shown.left, shown.top, shown.width, shown.height).into()),
            ("ExposureTime", exposure_us.into()),
            ("Gain", f64::from(gain).into()),
            ("Frames", frames.into()),
            (
                "Kind",
                match kind {
                    Kind::Single => "single",
                    Kind::Merged => "merged",
                    Kind::Hdr | Kind::LowLightHdr => "hdr",
                    Kind::Night => "night",
                }
                .into(),
            ),
            ("LightIndex", f64::from(photo.light_index).into()),
            ("Contrast", f64::from(photo.contrast).into()),
            ("WideRange", photo.wide.into()),
            ("Enlarged", photo.enlarged.into()),
            ("Faces", places(photo.faces)),
            ("Flash", photo.flash.into()),
            ("Timestamp", photo.timestamp_ns.into()),
        ]);
        Ok((picture.into(), facts))
    }
}

fn places(parts: Vec<Part>) -> Value<'static> {
    parts.into_iter().map(<(f64, f64, f64, f64)>::from).collect::<Vec<_>>().into()
}

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the stream ended")
}

fn failure(e: io::Error) -> fdo::Error {
    match e.kind() {
        io::ErrorKind::Unsupported => fdo::Error::NotSupported(e.to_string()),
        io::ErrorKind::ResourceBusy => fdo::Error::LimitsExceeded(e.to_string()),
        _ => fdo::Error::Failed(e.to_string()),
    }
}

fn lent(frame: RawFrame) -> (Fd<'static>, Facts) {
    let RawFrame { buffer, format, order, timestamp_ns, readout_ns, used, exposure_us, focus } = frame;
    let floats = |values: &[f32]| Value::from(values.iter().map(|v| f64::from(*v)).collect::<Vec<_>>());
    let [red, _, blue] = used.white_balance;
    let mut facts = HashMap::from([
        ("Width", format.width.into()),
        ("Height", format.height.into()),
        ("Stride", format.stride.into()),
        ("Format", order.packed().to_string().into()),
        ("Timestamp", timestamp_ns.into()),
        ("ReadoutTime", readout_ns.into()),
        ("ExposureTime", exposure_us.into()),
        ("Gain", f64::from(used.exposure.gain).into()),
        ("WhiteBalance", floats(&[red, blue])),
        ("ColourMatrix", floats(used.colour_matrix.as_flattened())),
    ]);
    if let Some(light) = used.light {
        facts.insert("Temperature", f64::from(light.temperature_k).into());
        light.matrix.map(|matrix| facts.insert("ColourMatrix", floats(&matrix)));
        light.notes.map(|notes| facts.insert("Notes", floats(&notes)));
    }
    if let Some(state) = focus {
        facts.insert("FocusState", name_of(state).into());
    }
    used.focus.map(|focus| facts.insert("FocusPosition", focus.into()));
    (buffer.into(), facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_and_descriptors_follow_their_own_take_after_a_failure() {
        use futures_lite::future::{block_on, poll_once};
        use parfocal_v4l2::{FourCc, PixelFormat, Rect};
        use std::{io::Read, os::unix::net::UnixDatagram, sync::mpsc};

        let (commands, rx) = mpsc::sync_channel(3);
        let (wake, _reader) = UnixDatagram::pair().unwrap();
        let photos = Photos { id: "main".into(), incarnation: 1, requests: Requests { commands, wake: wake.into() } };
        let request = || {
            let mut answer = Box::pin(photos.take(HashMap::new()));
            assert!(block_on(poll_once(&mut answer)).is_none());
            let Command::Photo(_, _, _, _, reply) = rx.try_recv().unwrap() else { panic!("no Take") };
            (reply, answer)
        };
        let (first, a) = request();
        let (middle, b) = request();
        let (last, c) = request();
        let finish = |reply: crate::Reply, timestamp_ns| {
            let (fd, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
            reply(Ok(Photo {
                picture: fd.into(),
                timestamp_ns,
                format: PixelFormat { width: 4, height: 2, fourcc: FourCc(0), stride: 4, size: 12 },
                shown: Rect { left: 0, top: 0, width: 4, height: 2 },
                exposure_us: 1.0,
                gain: 1.0,
                frames: 1,
                kind: Kind::Single,
                light_index: 0.0,
                contrast: 1.0,
                wide: false,
                enlarged: false,
                faces: vec![],
                flash: false,
            }));
            std::io::Write::write_all(&mut peer, &[timestamp_ns as u8]).unwrap();
            peer
        };
        let third = finish(last, 3);
        middle(Err(io::ErrorKind::TimedOut.into()));
        let first = finish(first, 1);
        assert!(matches!(block_on(b), Err(fdo::Error::Failed(_))));
        for (answer, mut peer, expected) in [(c, third, 3), (a, first, 1)] {
            let (fd, facts) = block_on(answer).unwrap();
            assert_eq!(facts["Timestamp"], Value::I64(expected));
            let mut byte = [0];
            UnixStream::from(OwnedFd::try_from(fd).unwrap()).read_exact(&mut byte).unwrap();
            assert_eq!(byte, [expected as u8]);
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn faces_have_one_type_also_without_any() {
        for faces in [vec![], vec![[0.1, 0.2, 0.3, 0.4]]] {
            let count = faces.len();
            let value = places(faces);
            assert_eq!(value.value_signature().to_string(), "a(dddd)");
            let got: Vec<(f64, f64, f64, f64)> = value.try_into().unwrap();
            assert_eq!(got, [(0.1, 0.2, 0.3, 0.4)][..count]);
        }
    }
}
