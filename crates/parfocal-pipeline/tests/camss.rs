//! Routing and mode choice with the graphs and sensor modes of two phones.

#[path = "../../parfocal-discovery/tests/phone/mod.rs"]
mod phone;

use parfocal_discovery::{BackendKind, MediaGraph, Profiles};
use parfocal_pipeline::{
    camss::{conflicts, processor, rank_modes, route, Output},
    StreamUse,
};
use parfocal_v4l2::{BayerOrder, Link, MbusFormat, Rect};
use phone::Phone;
use std::collections::HashSet;

fn names(graph: &MediaGraph, route: &[Link]) -> Vec<String> {
    route.iter().map(|l| graph.entities[&l.sink.entity].name.clone()).collect()
}

fn occupy(busy: &mut HashSet<u32>, sensor: u32, route: &[Link]) {
    busy.insert(sensor);
    busy.extend(route.iter().map(|l| l.sink.entity));
}

#[test]
fn every_camera_has_a_raw_path() {
    for name in ["sunfish", "a52q"] {
        let phone = Phone::load(&format!("path-{name}"), name);
        for camera in phone.graph.cameras() {
            let route = route(&phone.graph, camera.sensor, Output::Raw, &HashSet::new()).expect(&camera.id);
            let names = names(&phone.graph, &route);
            let tail: Vec<&str> = names.iter().rev().take(4).rev().map(String::as_str).collect();
            let phy = format!("msm_csiphy{}", camera.csiphy.unwrap());
            assert_eq!(tail, [&phy, "msm_csid0", "msm_vfe0_rdi0", "msm_vfe0_video0"], "{}", camera.id);
        }
    }
}

#[test]
fn graph_walk_finds_the_raw_endpoints_on_both_recorded_graphs() {
    for name in ["sunfish", "a52q"] {
        let phone = Phone::load(&format!("graph-{name}"), name);
        let graph = &phone.graph;
        for camera in graph.cameras() {
            let raw = route(graph, camera.sensor, Output::Raw, &HashSet::new()).expect(&camera.id);
            let paths = graph.raw_routes(camera.sensor, &HashSet::new());
            assert!(paths.iter().any(|path| path.last() == raw.last()), "{}", camera.id);
            assert!(graph.raw_routes(camera.sensor, &HashSet::from([raw[0].sink.entity])).is_empty());
        }
    }
}

#[test]
fn every_camera_has_a_processed_path() {
    for name in ["sunfish", "a52q"] {
        let phone = Phone::load(&format!("pix-{name}"), name);
        for camera in phone.graph.cameras() {
            let route = route(&phone.graph, camera.sensor, Output::Processed, &HashSet::new()).expect(&camera.id);
            let names = names(&phone.graph, &route);
            assert!(names.ends_with(&["msm_csid0", "msm_vfe0_pix", "msm_vfe0_video3"].map(String::from)), "{names:?}");
        }
    }
}

#[test]
fn either_missing_metadata_queue_leaves_raw_capture() {
    for name in ["sunfish", "a52q"] {
        for queue in ["params", "stats"] {
            let mut graph = Phone::load(&format!("{queue}-{name}"), name).graph;
            for e in graph.entities.values_mut().filter(|e| e.name.ends_with(queue)) {
                e.devnode = None;
            }
            for camera in graph.cameras() {
                let reason = processor(&graph, &camera).unwrap_err();
                assert!(reason.to_string().contains(queue), "{reason}");
                assert!(route(&graph, camera.sensor, Output::Raw, &HashSet::new()).is_some());
            }
        }
    }
}

#[test]
fn sc7280_has_only_raw_capture() {
    // One full VFE branch derived from camss.c (vfe_res_7280, Linux 47c71220f554).
    // Reuse the sensor and matching links from sunfish. This is not a recording of an SC7280.
    let mut graph = Phone::load("sc7280", "sunfish").graph;
    let branch = [
        "msm_csiphy2",
        "msm_csid0",
        "msm_vfe0_rdi0",
        "msm_vfe0_rdi1",
        "msm_vfe0_rdi2",
        "msm_vfe0_video0",
        "msm_vfe0_video1",
        "msm_vfe0_video2",
    ];
    graph.entities.retain(|_, e| e.name.starts_with("imx355") || branch.contains(&e.name.as_str()));
    graph.pads.retain(|p| graph.entities.contains_key(&p.id.entity));
    graph
        .links
        .retain(|l| graph.entities.contains_key(&l.source.entity) && graph.entities.contains_key(&l.sink.entity));
    graph.bridge.device.of_node.as_mut().unwrap().compatible = vec!["qcom,sc7280-camss".into()];
    let profiles = Profiles::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data"))).unwrap();
    let cameras = graph.cameras();
    assert_eq!(cameras.len(), 1);
    let camera = &cameras[0];
    assert_eq!(profiles.backend(&graph, camera), Some(BackendKind::GenericRaw));
    assert_eq!(graph.raw_routes(camera.sensor, &HashSet::new()).len(), 3);
    assert!(processor(&graph, camera).is_err());
    assert!(route(&graph, camera.sensor, Output::Processed, &HashSet::new()).is_none());
    assert!(route(&graph, camera.sensor, Output::Raw, &HashSet::new()).is_some());
}

#[test]
fn cameras_stream_together_unless_they_share_hardware() {
    let phone = Phone::load("together", "a52q");
    let sensor = |of_node| phone.camera(of_node).sensor;
    let mut busy = HashSet::new();
    for (of_node, csid) in [("camera@37", "msm_csid0"), ("camera@1a", "msm_csid1"), ("camera@3f", "msm_csid2")] {
        let route = route(&phone.graph, sensor(of_node), Output::Raw, &busy).expect(of_node);
        assert!(names(&phone.graph, &route).contains(&csid.into()), "{of_node}");
        occupy(&mut busy, sensor(of_node), &route);
    }
    assert!(phone.graph.cameras().iter().all(|c| route(&phone.graph, c.sensor, Output::Raw, &busy).is_none()));

    // The ultrawide camera shares a switch with the macro camera.
    let ultrawide =
        phone.graph.cameras().into_iter().find(|c| phone.graph.entities[&c.sensor].name.starts_with("s5k3l6"));
    let ultrawide = ultrawide.unwrap().sensor;
    let macro_route = route(&phone.graph, sensor("camera@3f"), Output::Raw, &HashSet::new()).unwrap();
    let mut busy = HashSet::new();
    occupy(&mut busy, sensor("camera@3f"), &macro_route);
    assert!(route(&phone.graph, ultrawide, Output::Raw, &busy).is_none());
    assert!(route(&phone.graph, sensor("camera@1a"), Output::Raw, &busy).is_some());
}

#[test]
fn conflicting_links_are_the_enabled_ones_that_touch_the_route() {
    for name in ["sunfish", "a52q"] {
        let phone = Phone::load(&format!("conflict-{name}"), name);
        for camera in phone.graph.cameras() {
            let route = route(&phone.graph, camera.sensor, Output::Raw, &HashSet::new()).unwrap();
            let conflicts: Vec<&Link> = conflicts(&phone.graph, &route).collect();
            let csid = route[route.len() - 3].sink.entity;
            for link in &phone.graph.links {
                let same = |r: &Link| (r.source, r.sink) == (link.source, link.sink);
                let extra_output = link.source.entity == csid && link.source.index != 1;
                let rival_input = route.iter().any(|r| r.sink == link.sink && r.source != link.source);
                if link.enabled() && !link.immutable() && (extra_output || rival_input) {
                    assert!(conflicts.iter().any(|c| same(c)), "{}: {link:?} stays on", camera.id);
                }
            }
            assert!(conflicts.iter().all(|c| c.enabled() && !c.immutable()));
        }
    }
}

fn chosen(modes: &[[u32; 4]], stream: StreamUse) -> (u32, u32) {
    let code = BayerOrder::RGGB.mbus();
    let modes = modes.iter().map(|&[width, height, crop_width, crop_height]| {
        let crop = Rect { left: 0, top: 0, width: crop_width, height: crop_height };
        (MbusFormat { width, height, code }, crop)
    });
    let best = rank_modes(modes.collect(), stream)[0].0;
    (best.width, best.height)
}

#[test]
fn mode_choice() {
    let hd = StreamUse::Preview { min_size: (1280, 720) };
    let s5kgw1p = [
        [4624, 3468, 4624, 3468],
        [2000, 1128, 4000, 2256],
        [4624, 2604, 4624, 2604],
        [4000, 3000, 4000, 3000],
        [9248, 6936, 4624, 3468],
    ];
    assert_eq!(chosen(&s5kgw1p, hd), (2000, 1128));
    assert_eq!(chosen(&s5kgw1p, StreamUse::Still { max_pixels: 20_000_000 }), (4624, 3468));
    assert_eq!(chosen(&s5kgw1p, StreamUse::Still { max_pixels: u32::MAX }), (9248, 6936));
    assert_eq!(chosen(&s5kgw1p, StreamUse::Still { max_pixels: 1 }), (2000, 1128));
    // Cut to 4:3, the binned mode would only show 65% of the width.
    assert_eq!(chosen(&s5kgw1p, StreamUse::Preview { min_size: (1440, 1080) }), (4000, 3000));
    assert_eq!(chosen(&s5kgw1p, StreamUse::Preview { min_size: (2560, 1440) }), (4000, 3000));

    for (size, readout) in [((1920, 1080), (4624, 2604)), ((1920, 1088), (4624, 2604)), ((1280, 960), (4624, 3468))] {
        assert_eq!(chosen(&s5kgw1p, StreamUse::Processed { size }), readout);
    }

    // The IMX363 driver reports the full array for its 16:9 modes too.
    let imx363 = [[4032, 3024], [2016, 1512], [2016, 1136], [4032, 2272]].map(|[w, h]| [w, h, 4032, 3024]);
    assert_eq!(chosen(&imx363, hd), (2016, 1136));
    assert_eq!(chosen(&imx363, StreamUse::Preview { min_size: (1440, 1080) }), (2016, 1512));

    // 1280x720 and 1920x1080 only show the middle of the picture.
    let imx355 = [
        [3280, 2464, 3280, 2464],
        [1920, 1080, 1920, 1080],
        [1640, 1232, 3280, 2464],
        [1640, 922, 3280, 1844],
        [1280, 720, 2560, 1440],
    ];
    assert_eq!(chosen(&imx355, hd), (1640, 922));
    assert_eq!(chosen(&imx355, StreamUse::Preview { min_size: (1280, 960) }), (1640, 1232));
    assert_eq!(chosen(&imx355, StreamUse::Preview { min_size: (8000, 6000) }), (3280, 2464));
}
