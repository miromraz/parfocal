use super::*;
use crate::{output_modes, pw};
use async_io::Timer;
use futures_lite::{future, StreamExt};
use parfocal_3a::FocusState;
use parfocal_discovery::Facing;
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
        area: (1280, 720),
        autofocus: true,
        max_gain: 32,
        mappable: true,
        flash: None,
        hdr_video: false,
        nodes: vec![],
    }
}

fn register(daemon: &mut Daemon<Worker>, id: &str) {
    use parfocal_discovery::{Camera, MediaGraph};
    use parfocal_v4l2::{DeviceInfo, RawTopology};

    let info = DeviceInfo { driver: "test".into(), model: String::new(), bus_info: String::new(), media_version: 0 };
    let graph = MediaGraph::build(&Roots::default(), (1, 3), info, RawTopology::default().parse().unwrap()).unwrap();
    let camera = Camera { id: id.into(), sensor: 1, csiphy: None, lens: None, flash: None };
    let stream =
        crate::SoftIspCamera::new(crate::SharedDevice::new("unused".into()), Arc::new(graph), camera, None, (0, 0));
    daemon.register(id.into(), vec![], Worker::new(stream).unwrap()).unwrap();
}

struct PrivateBus(Child);

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private(address: &str) -> (PrivateBus, String) {
    let mut daemon = PrivateBus(
        Process::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1", "--address", address])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let address = BufReader::new(daemon.0.stdout.take().unwrap()).lines().next().unwrap().unwrap();
    (daemon, address)
}

#[test]
fn private_bus() {
    let (_daemon, address) = private("unix:tmpdir=/tmp");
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
    let mut daemon = Daemon::default();
    register(&mut daemon, &fake.id);
    let addr = address.to_owned();
    let mut bus = Bus::spawn(move || Builder::address(addr.as_str()), None).unwrap();
    bus.publish(&mut daemon, std::iter::once(&fake));
    let client = Builder::address(address)?.build().await?;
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
    assert!(!bool::try_from(&props["Collecting"])?);
    let modes = Vec::<(String, u32, u32, u32, u32)>::try_from(props["Modes"].try_clone()?)?;
    assert_eq!(modes[0], ("NV12".into(), 1280, 720, 30, 1));
    let manager = Proxy::new(&client, service, ROOT, service).await?;
    assert!(matches!(manager.set_property("DefaultCamera", "missing").await, Err(fdo::Error::InvalidArgs(_))));
    assert!(matches!(manager.set_property("Torch", 0.0).await, Err(fdo::Error::NotSupported(_))));
    manager.set_property("DefaultCamera", fake.id.as_str()).await?;
    bus.apply(&mut daemon);
    assert_eq!(bus.preferred, daemon.incarnation(&fake.id));

    let camera = Proxy::new(&client, service, path.as_str(), Camera::name()).await?;
    let photos = Proxy::new(&client, service, path.as_str(), Photos::name()).await?;
    for gain in [f64::MAX, f64::MIN_POSITIVE] {
        assert!(photos.call::<_, _, ()>("Expose", &vec![(1000.0, gain)]).await.is_err());
    }
    assert!(camera.call::<_, _, ()>("TriggerAutofocus", &()).await.is_err());
    assert!(camera.set_property("ManualExposureTime", "wrong type").await.is_err());
    assert!(camera.set_property("ManualWhiteBalance", (1.0, 2.0)).await.is_err());
    assert!(camera.set_property("ManualWhiteBalance", (1.0, 2.0, 3.0, 4.0)).await.is_err());
    assert!(matches!(camera.set_property("ManualGain", f64::NAN).await, Err(fdo::Error::InvalidArgs(_))));
    camera.set_property("ManualExposureTime", 1234u32).await?;
    camera.set_property("ManualGain", 2.0).await?;
    camera.set_property("ManualWhiteBalance", (1.5, 1.0, 2.25)).await?;
    assert_eq!(camera.get_property::<u32>("ManualExposureTime").await?, 1234);
    bus.apply(&mut daemon);
    let m = daemon.camera(&fake.id).unwrap().manual();
    assert_eq!(m.exposure_us, Some(1234));
    assert_eq!(m.gain, Some(2.0));
    assert_eq!(m.white_balance, Some([1.5, 1.0, 2.25]));

    let mut failed = camera.receive_signal("Failed").await?;
    bus.failed(&fake.id, "could not start");
    assert_eq!(failed.next().await.unwrap().body().deserialize::<String>()?, "could not start");

    let properties = Proxy::new(&client, service, path.as_str(), "org.freedesktop.DBus.Properties").await?;
    let mut signals = properties.receive_signal("PropertiesChanged").await?;
    type Changes = (String, HashMap<String, OwnedValue>, Vec<String>);
    assert!(camera.set_property("Collecting", true).await.is_err());
    bus.last.cameras[0].transitions = 2;
    bus.updates.send(Update { snapshot: bus.last.clone(), failures: vec![] }).unwrap();
    for collecting in [true, false] {
        let (_, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
        assert_eq!(bool::try_from(&changed["Collecting"])?, collecting);
    }
    let status = Status {
        exposure_us: 1234.0,
        gain: 2.0,
        white_balance: [1.5, 1.0, 2.25],
        focus: Some(91),
        focus_state: None,
        temperature_k: None,
        light_index: 300.0,
        touch: Default::default(),
        too_close: false,
        face_count: 0,
        faces: Default::default(),
        gpu_ms: None,
        processed: false,
    };
    let update = |status: Option<Status>| {
        let cameras = vec![Reading { running: true, status, ..bus.last.cameras[0].clone() }];
        let snapshot = Snapshot { cameras, ..bus.last.clone() };
        bus.updates.send(Update { snapshot, failures: vec![] }).unwrap();
    };
    update(None);
    let (interface, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert_eq!(interface, Camera::name().as_str());
    assert!(changed.len() == 1 && bool::try_from(&changed["Active"])?, "from the start on, before the first picture");
    update(Some(status));
    let (_, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert_eq!(f64::try_from(&changed["ExposureTime"])?, 1234.0);
    assert_eq!(i32::try_from(&changed["FocusPosition"])?, 91);
    camera.call::<_, _, ()>("TriggerAutofocus", &()).await?;
    let Command::Focus(id, n) = bus.commands.try_recv().unwrap() else { panic!("no focus request") };
    assert_eq!(id, fake.id);
    assert_eq!(Some(n), daemon.incarnation(&fake.id));
    update(Some(Status { gpu_ms: Some(10.0), ..status }));
    update(Some(Status { gain: 3.0, ..status }));
    let (_, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert_eq!(changed.len(), 1);
    assert_eq!(f64::try_from(&changed["Gain"])?, 3.0);
    let mut faces = status.faces;
    faces[0] = Some([0.25, 0.5, 0.125, 0.25]);
    update(Some(Status { gain: 3.0, faces, ..status }));
    let (_, mut changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    let told: Vec<(f64, f64, f64, f64)> = changed.remove("Faces").unwrap().try_into()?;
    assert_eq!((told, changed.len()), (vec![(0.25, 0.5, 0.125, 0.25)], 0));
    daemon.simulate_restart(&fake.id);
    (bus.last.cameras[0].running, bus.last.cameras[0].status) = (true, Some(status));
    bus.last.revision = bus.revision;
    bus.next = Instant::now() + INTERVAL;
    bus.publish(&mut daemon, std::iter::once(&fake));
    assert!(bus.last.cameras[0].running && bus.last.cameras[0].status.is_none());
    let (_, changed, _): Changes = signals.next().await.unwrap().body().deserialize()?;
    assert!(!changed.contains_key("Active") && f64::try_from(&changed["ExposureTime"])? == 0.0);
    let mut removed = objects.receive_interfaces_removed().await?;
    let mut added = objects.receive_interfaces_added().await?;
    let (tx, rx) = mpsc::sync_channel(1);
    let live = std::mem::replace(&mut bus.updates, tx);
    bus.updates.send(Default::default()).unwrap();
    daemon.unregister(&fake.id);
    bus.publish(&mut daemon, std::iter::empty());
    register(&mut daemon, &fake.id);
    camera.set_property("ManualExposureTime", 5678u32).await?;
    manager.set_property("DefaultCamera", fake.id.as_str()).await?;
    bus.apply(&mut daemon);
    assert_eq!(daemon.camera(&fake.id).unwrap().manual(), Manual::default());
    assert_eq!(bus.preferred, None);
    rx.recv().unwrap();
    bus.updates = live;
    bus.publish(&mut daemon, std::iter::once(&fake));
    removed.next().await.unwrap();
    added.next().await.unwrap();
    let replacement = Proxy::new(&client, service, path.as_str(), Camera::name()).await?;
    assert_eq!(replacement.get_property::<u32>("ManualExposureTime").await?, 0);
    assert!(manager.get_property::<String>("DefaultCamera").await?.is_empty());
    replacement.set_property("ManualExposureTime", 1234u32).await?;
    bus.apply(&mut daemon);
    let saved = daemon.camera(&fake.id).unwrap().manual();
    assert_eq!(saved.exposure_us, Some(1234));

    daemon.unregister(&fake.id);
    register(&mut daemon, &fake.id);
    daemon.camera(&fake.id).unwrap().set_manual(saved);
    bus.publish(&mut daemon, std::iter::once(&fake));
    removed.next().await.unwrap();
    added.next().await.unwrap();
    let rebound = objects.get_managed_objects().await?;
    let props = &rebound[path][Camera::name().as_str()];
    assert_eq!(u32::try_from(&props["ManualExposureTime"])?, 1234);

    daemon.unregister(&fake.id);
    bus.publish(&mut daemon, std::iter::empty());
    // One signal for each interface, also from before.
    while !objects.get_managed_objects().await?.is_empty() {
        removed.next().await.unwrap();
    }
    assert!(manager.get_property::<String>("DefaultCamera").await?.is_empty());
    Ok(())
}

#[test]
fn a_change_is_told_soon() {
    let old = Status {
        exposure_us: 66671.0,
        gain: 102.0,
        white_balance: [1.8, 1.0, 2.2],
        focus: Some(1995),
        focus_state: Some(FocusState::Scanning),
        temperature_k: Some(5278.0),
        light_index: 400.0,
        touch: Default::default(),
        too_close: false,
        face_count: 0,
        faces: Default::default(),
        gpu_ms: None,
        processed: true,
    };
    let after = |new: Status| pause(Some(&old), Some(&new));
    assert_eq!(after(Status { gain: 102.5, focus: Some(2000), light_index: 401.0, ..old }), INTERVAL);
    assert_eq!(after(Status { exposure_us: 19998.0, ..old }), SOON);
    assert_eq!(after(Status { gain: 7.2, ..old }), SOON);
    assert_eq!(after(Status { temperature_k: Some(2883.0), ..old }), SOON);
    assert_eq!(after(Status { focus_state: Some(FocusState::Focused), ..old }), SOON);
    assert_eq!((pause(Some(&old), None), pause(None, None)), (Duration::ZERO, INTERVAL));
}

#[test]
fn reconnect() {
    async_io::block_on(future::or(recover(), async {
        Timer::after(Duration::from_secs(12)).await;
        panic!("D-Bus did not recover");
    }))
    .unwrap();
}

async fn recover() -> zbus::Result<()> {
    let dir = std::env::temp_dir().join(format!("parfocal-bus-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let address = format!("unix:path={}/bus", dir.display());
    let (server, _) = private(&address);
    let fake = description();
    let mut daemon = Daemon::default();
    register(&mut daemon, &fake.id);
    let service = Manager::name();
    let service = service.as_str();
    let client = Builder::address(address.as_str())?.build().await?;
    client.request_name(service).await?;
    let addr = address.clone();
    let brightness = dir.join("brightness");
    std::fs::write(&brightness, "0\n").unwrap();
    std::fs::write(dir.join("max_brightness"), "1\n").unwrap();
    let mut bus = Bus::spawn(move || Builder::address(addr.as_str()), Some(Torch::fake(dir.clone()))).unwrap();
    bus.publish(&mut daemon, std::iter::once(&fake));
    Timer::after(Duration::from_millis(300)).await;
    assert!(client.release_name(service).await?);
    let mut server = Some(server);
    for restart in [false, true] {
        let client = Builder::address(address.as_str())?.build().await?;
        let dbus = fdo::DBusProxy::new(&client).await?;
        loop {
            bus.apply(&mut daemon);
            bus.publish(&mut daemon, std::iter::once(&fake));
            if dbus.name_has_owner(service.try_into()?).await? {
                let objects =
                    fdo::ObjectManagerProxy::builder(&client).destination(service)?.path(ROOT)?.build().await?;
                if !objects.get_managed_objects().await?.is_empty() {
                    break;
                }
            }
            Timer::after(Duration::from_millis(20)).await;
        }
        let manager = Proxy::new(&client, service, ROOT, service).await?;
        let camera = Proxy::new(&client, service, path(&fake.id), Camera::name()).await?;
        if restart {
            assert_eq!(camera.get_property::<u32>("ManualExposureTime").await?, 1234);
            assert_eq!(manager.get_property::<String>("DefaultCamera").await?, fake.id);
            break;
        }
        manager.set_property("DefaultCamera", fake.id.as_str()).await?;
        camera.set_property("ManualExposureTime", 1234u32).await?;
        manager.set_property("Torch", 1.0).await?;
        assert_eq!(std::fs::read_to_string(&brightness).unwrap(), "1\n");
        bus.apply(&mut daemon);
        drop(server.take());
        while std::fs::read_to_string(&brightness).unwrap() != "0\n" {
            Timer::after(Duration::from_millis(20)).await;
        }
        server = Some(private(&address).0);
    }
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
    Ok(())
}
