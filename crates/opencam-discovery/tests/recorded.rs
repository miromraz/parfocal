//! Runs discovery against graphs and sysfs facts recorded on the two reference phones.

use opencam_discovery::{BackendKind, Camera, Facing, MediaGraph, Profiles, Roots, SoftIspMode, Tier};
use opencam_v4l2::{DeviceInfo, RawTopology};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data");

/// A directory that is removed with the value.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("opencam-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn link(&self, path: &str, target: &str) {
        let path = self.0.join(path);
        if !path.exists() {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(self.0.join(target), path).unwrap();
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Phone {
    board: Vec<String>,
    graph: MediaGraph,
}

impl Phone {
    fn load(test: &str, name: &str) -> Self {
        Self::load_edited(test, name, |t| t)
    }

    /// Rebuild the phone's sysfs and device tree, then run the real discovery code on it.
    fn load_edited(test: &str, name: &str, edit: impl Fn(String) -> String) -> Self {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name);
        let topology = edit(fs::read_to_string(fixture.with_extension("topology")).unwrap());
        let topology = topology.parse::<RawTopology>().unwrap().parse().unwrap();
        let dir = TempDir::new(test);
        let (mut board, mut media, mut devices) = (String::new(), None, vec![]);
        for line in fs::read_to_string(fixture.with_extension("sysfs")).unwrap().lines() {
            if let Some(list) = line.strip_prefix("board ") {
                board = list.replace(' ', "\0") + "\0";
            } else if let Some(m) = line.strip_prefix("media ") {
                let (number, path) = m.split_once(' ').unwrap();
                let (major, minor) = number.split_once(':').unwrap();
                fs::create_dir_all(dir.0.join("sys").join(path)).unwrap();
                dir.link(&format!("sys/dev/char/{number}"), &format!("sys/{path}"));
                media = Some((major.parse().unwrap(), minor.parse().unwrap()));
            } else if !line.starts_with('#') {
                devices.push(line.split('|').map(String::from).collect::<Vec<_>>());
            }
        }
        dir.write("dt/compatible", &board);
        for entity in &topology.entities {
            let Some((major, minor)) = entity.devnode else { continue };
            let find = |name: &str| devices.iter().find(|d| d[0] == name);
            let [_, device, of_node, compatible, rotation, orientation] =
                find(&entity.name).or(find("*")).unwrap().as_slice()
            else {
                panic!("bad fixture line")
            };
            dir.write(&format!("dt/{of_node}/compatible"), format!("{compatible}\0"));
            for (property, value) in [("rotation", rotation), ("orientation", orientation)] {
                if !value.is_empty() {
                    dir.write(&format!("dt/{of_node}/{property}"), value.parse::<u32>().unwrap().to_be_bytes());
                }
            }
            let node = format!("sys/{device}/video4linux/node{minor}");
            dir.write(&format!("{node}/uevent"), format!("MAJOR={major}\nMINOR={minor}\nDEVNAME=node{minor}\n"));
            dir.link(&format!("{node}/device"), &format!("sys/{device}"));
            dir.link(&format!("sys/{device}/of_node"), &format!("dt/{of_node}"));
            dir.link(&format!("sys/dev/char/{major}:{minor}"), &node);
        }
        let roots = Roots { sys: dir.0.join("sys"), dev: dir.0.join("dev"), device_tree: dir.0.join("dt") };
        let info = DeviceInfo {
            driver: "qcom-camss".into(),
            model: String::new(),
            bus_info: String::new(),
            media_version: 0x70400,
        };
        let graph = MediaGraph::build(&roots, media.unwrap(), info, topology).unwrap();
        Self { board: roots.board_compatible().unwrap(), graph }
    }

    fn camera(&self, of_node: &str) -> Camera {
        self.graph.cameras().into_iter().find(|c| c.id.ends_with(of_node)).expect(of_node)
    }

    fn label(&self, profiles: &Profiles, of_node: &str) -> Option<String> {
        profiles.resolve(&self.board, &self.graph, &self.camera(of_node)).label
    }
}

/// Profiles from one file, with every named tuning file present.
fn profiles(test: &str, text: &str) -> opencam_discovery::Result<Profiles> {
    let dir = TempDir::new(test);
    for name in ["board", "soc", "family", "sensor"] {
        dir.write(&format!("tuning/{name}.toml"), "");
    }
    dir.write("platforms/test.toml", text);
    Profiles::load(&dir.0)
}

#[test]
fn sunfish_graph_has_the_raw_capture_path() {
    let phone = Phone::load("path", "sunfish");
    let graph = &phone.graph;
    let id = |name: &str| graph.entities.values().find(|e| e.name == name).expect(name).id;
    // (from, its source pad, to, its sink pad), as in the CAMSS driver.
    for (from, source, to, sink) in [
        ("imx363 12-001a", 0, "msm_csiphy0", 0),
        ("msm_csiphy0", 1, "msm_csid0", 0),
        ("msm_csid0", 1, "msm_vfe0_rdi0", 0),
        ("msm_vfe0_rdi0", 1, "msm_vfe0_video0", 0),
    ] {
        let link = graph.outgoing(id(from)).find(|l| l.sink.entity == id(to)).expect(to);
        assert_eq!((link.source.index, link.sink.index), (source, sink), "{from} -> {to}");
    }
    let sensor = graph.outgoing(id("imx363 12-001a")).next().unwrap();
    assert!(sensor.enabled() && sensor.immutable());
    assert_eq!(graph.entities[&id("msm_vfe0_video0")].devnode.iter().count(), 1);
}

#[test]
fn sunfish_cameras() {
    let phone = Phone::load("sunfish", "sunfish");
    let profiles = Profiles::load(Path::new(DATA)).unwrap();
    assert_eq!(phone.board, ["google,sunfish", "qcom,sm7150"]);
    assert_eq!(phone.graph.bridge.compatible(), ["qcom,sm7150-camss"]);
    let rule = profiles.bridge(&phone.graph.bridge).unwrap();
    assert_eq!((rule.backend, rule.softisp), (BackendKind::QcomCamssRdi, SoftIspMode::Required));
    assert_eq!(profiles.platform(&phone.board).unwrap().name, "Google Pixel 4a");

    // Both sensors answer at I2C address 0x1a.
    let rear = phone.camera("i2c-bus@0/camera@1a");
    let front = phone.camera("i2c-bus@1/camera@1a");
    assert_eq!((rear.csiphy, front.csiphy), (Some(0), Some(2)));
    assert_eq!(phone.graph.entities[&rear.lens.unwrap()].name, "lc898219xi 12-0072");
    assert_eq!(front.lens, None);
    let [rear, front] = [rear, front].map(|c| profiles.resolve(&phone.board, &phone.graph, &c));
    assert_eq!((rear.facing, rear.rotation), (Some(Facing::Back), Some(270)));
    assert_eq!((front.facing, front.rotation), (Some(Facing::Front), Some(270)));
    assert!(rear.tuning.unwrap().path.ends_with("sony,imx363.toml"));
    assert!(front.tuning.unwrap().path.ends_with("sony,imx355.toml"));
}

#[test]
fn a52q_tells_identical_sensors_apart() {
    let phone = Phone::load("a52q", "a52q");
    let shipped = Profiles::load(Path::new(DATA)).unwrap();
    let rule = shipped.bridge(&phone.graph.bridge).unwrap();
    assert_eq!(rule.backend, BackendKind::QcomCamssRdi, "SM7125 uses the SM7150 backend");
    let labels = |p: &Profiles| ["camera@37", "camera@3f"].map(|n| phone.label(p, n).unwrap());
    assert_eq!(labels(&shipped), ["Depth", "Macro"]);
    assert_eq!(phone.label(&shipped, "cci@ac4a000/i2c-bus@0/camera@2d").unwrap(), "Main");
    assert_eq!(phone.label(&shipped, "cci@ac4a000/i2c-bus@1/camera@2d").unwrap(), "Ultrawide");

    // The other two ways to select a module.
    let gc5035 = |name: &str, at: &str| {
        format!("[[module]]\nsensor = \"galaxycore,gc5035\"\nlabel = \"{name}\"\nat = {{ {at} }}\n")
    };
    let by_address = gc5035("low", "i2c_address = 0x37") + &gc5035("high", "i2c_address = 0x3f");
    assert_eq!(labels(&profiles("address", &by_address).unwrap()), ["low", "high"]);
    // The macro camera reaches csiphy3 through a video-mux that starts disabled.
    let by_phy = gc5035("direct", "csiphy = 1") + &gc5035("switched", "csiphy = 3");
    assert_eq!(labels(&profiles("phy", &by_phy).unwrap()), ["direct", "switched"]);

    let ids: std::collections::HashSet<_> = phone.graph.cameras().into_iter().map(|c| c.id).collect();
    assert_eq!(ids.len(), 5);
}

#[test]
fn tuning_falls_back_from_board_to_generic() {
    let phone = Phone::load("chain", "sunfish");
    let camera = phone.camera("i2c-bus@0/camera@1a");
    let bridge = "[[bridge]]\ncompatible = [\"qcom,sm7150-camss\"]\nfamily = \"camss\"\nbackend = \"qcom-camss-rdi\"\nsoftisp = \"required\"\n";
    let rule =
        |key: &str, tuning: &str| format!("[[module]]\n{key}\nsensor = \"sony,imx363\"\ntuning = \"{tuning}.toml\"\n");
    // Least specific first, so that file order cannot produce the right answer.
    let rules = [
        (Tier::Sensor, rule("", "sensor")),
        (Tier::Family, rule("family = \"camss\"", "family")),
        (Tier::Soc, rule("soc = \"qcom,sm7150-camss\"", "soc")),
        (Tier::Board, rule("board = \"google,sunfish\"", "board")),
    ];
    for count in (0..=rules.len()).rev() {
        let text: String = rules[..count].iter().map(|(_, r)| r.as_str()).collect();
        let p = profiles("chain-data", &format!("{bridge}{text}")).unwrap();
        let tier = p.resolve(&phone.board, &phone.graph, &camera).tuning.map(|t| t.tier);
        assert_eq!(tier, count.checked_sub(1).map(|i| rules[i].0));
    }

    // Rules for another board, SoC, family or sensor never apply.
    let foreign = [
        rule("board = \"samsung,a52q\"", "board"),
        rule("soc = \"qcom,sc7180-camss\"", "soc"),
        rule("family = \"rkisp1\"", "family"),
        rule("", "sensor").replace("imx363", "imx355"),
    ];
    let p = profiles("foreign", &format!("{bridge}{}", foreign.concat())).unwrap();
    assert_eq!(p.resolve(&phone.board, &phone.graph, &camera).tuning, None);
}

#[test]
fn settings_fall_back_one_by_one() {
    let phone = Phone::load("fields", "sunfish");
    let p = profiles(
        "fields-data",
        "[[module]]\nsensor = \"sony,imx363\"\nlabel = \"any\"\ntuning = \"sensor.toml\"\n\
         [[module]]\nboard = \"google,sunfish\"\nsensor = \"sony,imx363\"\nlabel = \"Rear\"\nrotation = 90\n",
    )
    .unwrap();
    let r = p.resolve(&phone.board, &phone.graph, &phone.camera("i2c-bus@0/camera@1a"));
    assert_eq!(r.label.as_deref(), Some("Rear"));
    assert_eq!(r.rotation, Some(90), "a profile replaces the device tree value");
    assert_eq!(r.facing, Some(Facing::Back), "the device tree fills in the rest");
    assert_eq!(r.tuning.unwrap().tier, Tier::Sensor);
}

#[test]
fn a_camera_without_a_lens_still_appears() {
    let without_lens = |t: String| {
        let keep = |l: &&str| !(l.starts_with("link") && l.contains(" 0x2000000"));
        let edited: String = t.lines().filter(keep).flat_map(|l| [l, "\n"]).collect();
        assert!(edited != t, "the fixture has no ancillary link to remove");
        edited
    };
    let phone = Phone::load_edited("no-lens", "sunfish", without_lens);
    assert_eq!(phone.graph.cameras().len(), 2);
    assert_eq!(phone.camera("i2c-bus@0/camera@1a").lens, None);
}

#[test]
fn a_device_without_a_device_tree_node_matches_by_driver() {
    // A USB camera: the sensor entity has no device node, and the bridge no of_node.
    let dir = TempDir::new("usb");
    fs::create_dir_all(dir.0.join("sys/devices/usb1/1-1/1-1:1.0/media0")).unwrap();
    dir.link("sys/dev/char/234:0", "sys/devices/usb1/1-1/1-1:1.0/media0");
    let roots = Roots { sys: dir.0.join("sys"), dev: dir.0.join("dev"), device_tree: dir.0.join("none") };
    let topology = "topology 1\nentity 1 0x10001 0x1 Webcam\nentity 8 0x20001 0x0 Camera 1\n\
                    pad 9 8 0x2 0\npad 5 1 0x1 0\nlink 10 9 5 0x3\n";
    let topology = topology.parse::<RawTopology>().unwrap().parse().unwrap();
    let info = DeviceInfo {
        driver: "uvcvideo".into(),
        model: "Webcam".into(),
        bus_info: "usb-xhci-1".into(),
        media_version: 0x70400,
    };
    let graph = MediaGraph::build(&roots, (234, 0), info, topology).unwrap();
    let camera = graph.cameras().remove(0);
    assert_eq!(camera.id, "uvcvideo/usb-xhci-1/Camera 1");
    assert_eq!(roots.board_compatible().unwrap(), Vec::<String>::new());

    let rule =
        |key: &str| format!("[[bridge]]\n{key}\nfamily = \"test\"\nbackend = \"hardware-isp\"\nsoftisp = \"off\"\n");
    assert!(profiles("usb-yes", &rule("driver = \"uvcvideo\"")).unwrap().bridge(&graph.bridge).is_some());
    assert!(profiles("usb-no", &rule("driver = \"vimc\"")).unwrap().bridge(&graph.bridge).is_none());
    let r = Profiles::load(Path::new(DATA)).unwrap().resolve(&[], &graph, &camera);
    assert!(r.tuning.is_none() && r.facing.is_none() && r.label.is_none());

    // A driver rule must not catch a device that has a compatible of its own.
    let phone = Phone::load("usb-of", "sunfish");
    assert!(profiles("usb-of-data", &rule("driver = \"qcom-camss\"")).unwrap().bridge(&phone.graph.bridge).is_none());
}

#[test]
fn broken_topologies_are_rejected() {
    let parse = |t: &str| t.parse::<RawTopology>().and_then(|raw| raw.parse());
    let good = "entity 1 0x20001 0x0 a\nentity 2 0x4002 0x0 b\npad 3 1 0x2 0\npad 4 2 0x1 0\nlink 5 3 4 0x0\n";
    assert_eq!(parse(good).unwrap().links.len(), 1);
    for (from, to) in [
        ("link 5 3 4", "link 5 3 9"),                // unknown pad
        ("pad 4 2", "pad 4 7"),                      // unknown entity
        ("0x1 0\n", "0x1 70000\n"),                  // pad index too large
        ("0x4002", "0xzz"),                          // not a number
        ("link 5 3 4 0x0", "link 5 3"),              // short line
        ("link 5 3 4 0x0", "link 5 1 9 0x20000000"), // ancillary link to nothing
    ] {
        let bad = good.replace(from, to);
        assert_ne!(bad, good);
        assert!(parse(&bad).is_err(), "accepted:\n{bad}");
    }
    let name = "x".repeat(64);
    assert!(parse(&format!("entity 1 0x0 0x0 {name}\n")).is_err(), "names need room for a NUL");
}

#[test]
fn bad_profiles_are_rejected() {
    let module = "[[module]]\nsensor = \"a,b\"\n";
    let bridge = "[[bridge]]\nfamily = \"f\"\nbackend = \"hardware-isp\"\nsoftisp = \"off\"\n";
    let named = format!("{bridge}driver = \"d\"\n");
    assert!(profiles("ok", &format!("{module}{named}")).is_ok());
    for (i, text) in [
        format!("{module}labl = \"typo\"\n"),
        format!("{module}board = \"b\"\nsoc = \"s\"\n"),
        format!("{module}{module}"),
        format!("{module}rotation = 360\n"),
        format!("{module}tuning = \"missing.toml\"\n"),
        bridge.to_string(),
        format!("{named}{named}"),
        named.replace("hardware-isp", "magic"),
    ]
    .iter()
    .enumerate()
    {
        let error = profiles(&format!("bad{i}"), text).expect_err(text).to_string();
        assert!(error.contains("test.toml"), "the message has to name the file: {error}");
    }
}
