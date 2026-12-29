use super::*;
use crate::{output_modes, pw};
use async_io::Timer;
use futures_lite::{future, StreamExt};
use opencam_discovery::Facing;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command as Process, Stdio},
};
use zbus::{zvariant::OwnedValue, Proxy};

pub(super) fn description() -> CameraDescription {
    CameraDescription {
        id: "board/sensor@1a".into(),
        name: "Rear".into(),
        facing: Some(Facing::Back),
        rotation: Some(270),
        modes: output_modes(&[(1280, 720)]),
        mappable: true,
    }
}

struct PrivateBus(Child);

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn private_bus() {
    let mut daemon = PrivateBus(
        Process::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let address = BufReader::new(daemon.0.stdout.take().unwrap()).lines().next().unwrap().unwrap();
    async_io::block_on(future::or(exercise(&address), async {
        Timer::after(Duration::from_secs(8)).await;
        panic!("private bus timed out");
    }))
    .unwrap();
}

async fn exercise(address: &str) -> zbus::Result<()> {
    let service = Manager::name();
    let service = service.as_str();
    let fake = description();
    let mut bus = Bus::spawn(Builder::address(address)?, None).unwrap();
    bus.publish(&mut Daemon::default(), std::iter::once(&fake));
    let client = Builder::address(address)?.build().await?;
    // Avoid activating an installed daemon while our fake server starts.
    let dbus = fdo::DBusProxy::new(&client).await?;
    while !dbus.name_has_owner(service.try_into()?).await? {
        Timer::after(Duration::from_millis(10)).await;
    }
    let objects = fdo::ObjectManagerProxy::builder(&client).destination(service)?.path(ROOT)?.build().await?;
    let paths = loop {
        let found = objects.get_managed_objects().await?;
        if !found.is_empty() {
            break found;
        }
        Timer::after(Duration::from_millis(10)).await;
    };
    assert_eq!(paths.len(), 1);
    let (path, interfaces) = paths.iter().next().unwrap();
    let props = interfaces.get(Camera::name().as_str()).unwrap();
    assert_eq!(<&str>::try_from(&props["Id"])?, fake.id);
    assert_eq!(<&str>::try_from(&props["Name"])?, "Rear");
    assert_eq!(<&str>::try_from(&props["Facing"])?, "back");
    assert_eq!(<&str>::try_from(&props["NodeName"])?, pw::node_name(&fake.id));
    assert_eq!(i32::try_from(&props["Rotation"])?, 270);
    assert!(!bool::try_from(&props["Active"])?);
    let modes = Vec::<(String, u32, u32, u32, u32)>::try_from(props["Modes"].try_clone()?)?;
    assert_eq!(modes[0], ("NV12".into(), 1280, 720, 30, 1));
    let manager = Proxy::new(&client, service, ROOT, service).await?;
    assert!(matches!(manager.set_property("DefaultCamera", "missing").await, Err(fdo::Error::InvalidArgs(_))));
    assert!(matches!(manager.set_property("Torch", 0.0).await, Err(fdo::Error::NotSupported(_))));
    manager.set_property("DefaultCamera", fake.id.as_str()).await?;
    assert!(matches!(bus.commands.try_recv(), Ok(Command::Prefer(id)) if id == fake.id));

    let camera = Proxy::new(&client, service, path.as_str(), Camera::name()).await?;
    assert!(camera.call::<_, _, ()>("TriggerAutofocus", &()).await.is_err());
    assert!(camera.set_property("ManualExposureTime", "wrong type").await.is_err());
    assert!(camera.set_property("ManualWhiteBalance", (1.0, 2.0)).await.is_err());
    assert!(camera.set_property("ManualWhiteBalance", (1.0, 2.0, 3.0, 4.0)).await.is_err());
    assert!(matches!(camera.set_property("ManualGain", f64::NAN).await, Err(fdo::Error::InvalidArgs(_))));
    camera.set_property("ManualExposureTime", 1234u32).await?;
    camera.set_property("ManualGain", 2.0).await?;
    camera.set_property("ManualWhiteBalance", (1.5, 1.0, 2.25)).await?;
    assert_eq!(camera.get_property::<u32>("ManualExposureTime").await?, 1234);
    let last = bus.commands.try_iter().last().unwrap();
    let Command::Set(id, m) = last else { panic!("no manual update") };
    assert_eq!(id, fake.id);
    assert_eq!(m.exposure_us, Some(1234));
    assert_eq!(m.gain, Some(2.0));
    assert_eq!(m.white_balance, Some([1.5, 1.0, 2.25]));

    let properties = Proxy::new(&client, service, path.as_str(), "org.freedesktop.DBus.Properties").await?;
    let mut signals = properties.receive_signal("PropertiesChanged").await?;
    let status =
        Status { exposure_us: 1234.0, gain: 2.0, white_balance: [1.5, 1.0, 2.25], focus: Some(91), gpu_ms: None };
    let update = |s| bus.updates.send(vec![(fake.clone(), s)]).unwrap();
    update(Some(status));
    type Changes = (String, HashMap<String, OwnedValue>, Vec<String>);
    let (interface, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert_eq!(interface, Camera::name().as_str());
    assert!(bool::try_from(&changed["Active"])?);
    assert_eq!(f64::try_from(&changed["ExposureTime"])?, 1234.0);
    assert_eq!(i32::try_from(&changed["FocusPosition"])?, 91);
    camera.call::<_, _, ()>("TriggerAutofocus", &()).await?;
    assert!(matches!(bus.commands.try_recv(), Ok(Command::Focus(id)) if id == fake.id));
    update(Some(Status { gpu_ms: Some(10.0), ..status }));
    update(Some(Status { gain: 3.0, ..status }));
    let (_, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert_eq!(changed.len(), 1);
    assert_eq!(f64::try_from(&changed["Gain"])?, 3.0);
    update(None);
    let (_, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert!(!bool::try_from(&changed["Active"])?);
    let mut removed = objects.receive_interfaces_removed().await?;
    bus.updates.send(vec![]).unwrap();
    removed.next().await.unwrap();
    assert!(objects.get_managed_objects().await?.is_empty());
    assert!(manager.get_property::<String>("DefaultCamera").await?.is_empty());
    Ok(())
}
