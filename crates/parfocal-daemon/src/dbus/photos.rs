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

/// Most raw frames that a program can borrow at once.
const MOST: u32 = 16;

type Facts = HashMap<&'static str, Value<'static>>;

/// Apart from the camera's other controls, because an object that waits for a photo cannot
/// change its properties.
pub(super) struct Photos {
    pub id: String,
    pub incarnation: u64,
    pub requests: Requests,
}

#[zbus::interface(name = "local.parfocal.Parfocal1.Photos")]
impl Photos {
    /// Keep raw frames ready, for the next stream if none runs, until it was off for two seconds. They
    /// take about 200 MB. Without this, the first photo restarts the stream.
    ///
    /// The option `Mode` chooses the kind of the photos: `auto`, `hdr` for high dynamic range,
    /// `plain` for none of it, or `night`, which takes 100 MB more. The option `Raws` (a number up
    /// to 16) makes room for so many raw frames that `Borrow` can lend.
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

    /// Lend up to `count` of the newest raw frames, oldest first, to a program that makes photos
    /// of its own. `Prepare` with `Raws` has to come first. The first descriptor is the loan:
    /// the sensor gets the buffers back when it is closed. The others are DMA-BUFs.
    async fn borrow(&self, count: u32) -> fdo::Result<(Fd<'static>, Vec<(Fd<'static>, Facts)>)> {
        let (tx, rx) = async_channel::bounded(1);
        let reply = Box::new(move |raws| drop(tx.try_send(raws)));
        self.requests.send(Command::Raws(self.id.clone(), self.incarnation, count.clamp(1, MOST), reply))?;
        let RawFrames { frames, lease } = rx.recv().await.unwrap_or_else(|_| Err(gone())).map_err(failure)?;
        Ok((lease.into(), frames.into_iter().map(lent).collect()))
    }

    /// Take the next frames with these exposures in microseconds and gains of the sensor, one each,
    /// with up to 255 different ones. Until all of them are lent, `Borrow` gives only those, oldest first, and waits
    /// for them. A frame can have another exposure than asked for, so compare its facts. The
    /// stream shows none of these frames, and its brightness, colour and focus stay as they are
    /// meanwhile. An empty list ends one that is not finished, and so do ten seconds without
    /// `Borrow`.
    fn expose(&self, frames: Vec<(f64, f64)>) -> fdo::Result<()> {
        let good = |v: f64| v.is_finite() && v > 0.0;
        let different = (0..frames.len()).filter(|i| !frames[..*i].contains(&frames[*i])).count();
        let few = frames.len() <= 512 && different <= u8::MAX.into();
        if !few || !frames.iter().all(|(us, gain)| good(*us) && good(*gain)) {
            return Err(fdo::Error::InvalidArgs("no exposures for frames".into()));
        }
        self.requests.send(Command::Expose(self.id.clone(), self.incarnation, frames))
    }

    /// Show the picture without a tone curve, as dark as the frames of a photo, for a program that
    /// gives it the tones of its photos. All viewers of the camera get it like that until the
    /// program closes the socket. Every message there is about one frame: its number as in
    /// the picture's header (`u32`), then as `f32` the exposure in milliseconds times the gain of
    /// the sensor, the gain that the picture has besides, and the 16 `Notes` that `Borrow`
    /// has, too. Without a control service that can do this, nothing changes and nothing comes.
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

    /// Take a photo of this moment while the stream goes on. Returns NV12 data without
    /// padding and facts about it. With the option `Full` (a boolean), it has all pixels of a
    /// sensor that has four of them for each colour filter, and the stream pauses. In little
    /// light it is a normal photo that was enlarged, and the fact `Enlarged` is true. The fact
    /// `Faces` has left, top, width and height of each, as fractions of the photo.
    ///
    /// With the option `Burst` (a boolean), it is one frame, at least three after that of the
    /// call before. Up to 16 calls can wait for their frames while others are in the works.
    /// To end a burst, stop calling and drop the photos with a later `Timestamp`.
    /// These have no `Faces`.
    ///
    /// The option `Flash` lights the scene with the phone's lamp: `on`, `auto` for that only in
    /// little light, or `off`. The control service first looks at the scene in this light for about two
    /// seconds, and the photo is one frame. The fact `Flash` says whether it was lit. Without all that this
    /// needs (see the camera's property `Flash`) it is an ordinary photo. A burst has no flash.
    ///
    /// With the option `Raw` (a boolean) beside `Full`, it is the frame as the sensor sent it, in any
    /// light: a DMA-BUF that belongs to the caller, with the facts that `Borrow` has.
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
