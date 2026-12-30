use super::{Command, Requests};
use crate::Photo;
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
    /// Keep raw frames ready, until the stream ends or for the next one if none runs. They
    /// take about 100 MB. Without this, the first photo restarts the stream.
    fn prepare(&self) -> fdo::Result<()> {
        self.requests.send(Command::Prepare(self.id.clone(), self.incarnation))
    }

    /// Take a photo of this moment while the stream goes on. Returns NV12 data and facts about
    /// it. There are no options yet.
    async fn take(
        &self,
        options: HashMap<String, Value<'_>>,
    ) -> fdo::Result<(Fd<'static>, HashMap<&'static str, Value<'static>>)> {
        if let Some(name) = options.keys().next() {
            return Err(fdo::Error::InvalidArgs(format!("unknown option {name}")));
        }
        let (tx, rx) = async_channel::bounded(1);
        let reply = Box::new(move |photo| drop(tx.try_send(photo)));
        self.requests.send(Command::Photo(self.id.clone(), self.incarnation, reply))?;
        let gone = || io::Error::new(io::ErrorKind::NotConnected, "the stream ended");
        let photo = rx.recv().await.unwrap_or_else(|_| Err(gone()));
        let Photo { picture, format, shown, exposure_us, gain, frames, timestamp_ns } =
            photo.map_err(|e| match e.kind() {
                io::ErrorKind::Unsupported => fdo::Error::NotSupported(e.to_string()),
                io::ErrorKind::ResourceBusy => fdo::Error::LimitsExceeded(e.to_string()),
                _ => fdo::Error::Failed(e.to_string()),
            })?;
        let facts = HashMap::from([
            ("Width", format.width.into()),
            ("Height", format.height.into()),
            ("Stride", format.stride.into()),
            ("Shown", (shown.left, shown.top, shown.width, shown.height).into()),
            ("ExposureTime", exposure_us.into()),
            ("Gain", f64::from(gain).into()),
            ("Frames", frames.into()),
            ("Timestamp", timestamp_ns.into()),
        ]);
        Ok((picture.into(), facts))
    }
}
