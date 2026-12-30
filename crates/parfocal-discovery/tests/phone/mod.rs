//! Rebuilds a recorded phone. The pipeline tests use this file too.
#![allow(dead_code)] // Not every test program needs all of it.

use parfocal_discovery::{Camera, MediaGraph, Profiles, Roots};
use parfocal_v4l2::{DeviceInfo, RawTopology};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

/// A directory that is removed with the value.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("parfocal-{}-{name}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    pub fn link(&self, path: &str, target: &str) {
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

pub struct Phone {
    pub board: Vec<String>,
    pub graph: MediaGraph,
}

impl Phone {
    pub fn load(test: &str, name: &str) -> Self {
        Self::load_edited(test, name, |t| t)
    }

    /// Rebuild the phone's sysfs and device tree, then run the real discovery code on it.
    pub fn load_edited(test: &str, name: &str, edit: impl Fn(String) -> String) -> Self {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../parfocal-discovery/tests/fixtures").join(name);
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

    pub fn camera(&self, of_node: &str) -> Camera {
        self.graph.cameras().into_iter().find(|c| c.id.ends_with(of_node)).expect(of_node)
    }

    pub fn label(&self, profiles: &Profiles, of_node: &str) -> Option<String> {
        profiles.resolve(&self.board, &self.graph, &self.camera(of_node)).label
    }
}
