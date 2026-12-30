use super::{Command, Requests};
use crate::{Photo, Size};
use parfocal_pipeline::{choice::Wish, developer::Kind};
use std::{collections::HashMap, io};
use zbus::{
    fdo,
    zvariant::{Fd, Value},
};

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
    /// `plain` for none of it, or `night`, which takes 100 MB more.
    fn prepare(&self, options: HashMap<String, Value<'_>>) -> fdo::Result<()> {
        let mut mode = Wish::Automatic;
        for (name, value) in &options {
            mode = match (&name[..], value.downcast_ref::<&str>()) {
                ("Mode", Ok("auto")) => Wish::Automatic,
                ("Mode", Ok("hdr")) => Wish::HighDynamicRange,
                ("Mode", Ok("plain")) => Wish::Plain,
                ("Mode", Ok("night")) => Wish::Night,
                _ => return Err(fdo::Error::InvalidArgs(format!("unknown option {name}: {value}"))),
            };
        }
        self.requests.send(Command::Prepare(self.id.clone(), self.incarnation, mode))
    }

    /// Take a photo of this moment while the stream goes on. Returns NV12 data without
    /// padding and facts about it. With the option `Full` (a boolean), it has all pixels of a
    /// sensor that has four of them for each colour filter, and the stream pauses. In little
    /// light it is a normal photo that was enlarged, and the fact `Enlarged` is true.
    async fn take(
        &self,
        options: HashMap<String, Value<'_>>,
    ) -> fdo::Result<(Fd<'static>, HashMap<&'static str, Value<'static>>)> {
        let mut size = Size::Normal;
        for (name, value) in &options {
            match (&name[..], value) {
                ("Full", Value::Bool(full)) => size = if *full { Size::Full } else { Size::Normal },
                _ => return Err(fdo::Error::InvalidArgs(format!("unknown option {name}: {value}"))),
            }
        }
        let (tx, rx) = async_channel::bounded(1);
        let reply = Box::new(move |photo| drop(tx.try_send(photo)));
        self.requests.send(Command::Photo(self.id.clone(), self.incarnation, size, reply))?;
        let gone = || io::Error::new(io::ErrorKind::NotConnected, "the stream ended");
        let photo = rx.recv().await.unwrap_or_else(|_| Err(gone()));
        let Photo { picture, format, shown, exposure_us, gain, frames, kind, enlarged, timestamp_ns } =
            photo.map_err(|e| match e.kind() {
                io::ErrorKind::Unsupported => fdo::Error::NotSupported(e.to_string()),
                io::ErrorKind::ResourceBusy => fdo::Error::LimitsExceeded(e.to_string()),
                _ => fdo::Error::Failed(e.to_string()),
            })?;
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
            ("Enlarged", enlarged.into()),
            ("Timestamp", timestamp_ns.into()),
        ]);
        Ok((picture.into(), facts))
    }
}
