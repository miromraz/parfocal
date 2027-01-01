//! All files here are made up.

use super::{android::mapping, chromatix::*, library::Layout, memory::Place, *};
use std::io::Cursor;

type Symbol = (u64, &'static str, i32, Vec<u8>);

/// Use cases are (id, kind, value, parent).
fn blob(symbols: &[Symbol], cases: &[(u64, u32, u32, u64)]) -> Vec<u8> {
    let mut out = vec![0; 232];
    out[..21].copy_from_slice(b"QTI Chromatix Header\0");
    out[40..63].copy_from_slice(b"Parameter Parser V1.4.0");
    let (mut table, mut pool, mut tree) = (vec![], vec![], vec![]);
    for (id, name, mode, data) in symbols {
        table.extend(id.to_le_bytes());
        table.extend(name.bytes().chain([0; 40]).take(40));
        table.extend(mode.to_le_bytes());
        table.extend([0; 4]);
        table.extend((pool.len() as u64).to_le_bytes());
        table.extend((data.len() as u64).to_le_bytes());
        pool.extend(data);
    }
    for (id, kind, value, parent) in cases {
        tree.extend(id.to_le_bytes());
        tree.extend(kind.to_le_bytes());
        tree.extend(value.to_le_bytes());
        tree.extend(parent.to_le_bytes());
    }
    for (i, part) in [table, pool, tree].into_iter().enumerate() {
        for (at, v) in [i as u64, out.len() as u64, part.len() as u64].into_iter().enumerate() {
            out[160 + 24 * i + 8 * at..][..8].copy_from_slice(&v.to_le_bytes());
        }
        out.extend(part);
    }
    let size = out.len() as u32;
    out[28..32].copy_from_slice(&size.to_le_bytes());
    out
}

/// A record of this size with values at some bytes: whole numbers, then floats.
fn record(size: usize, whole: &[(usize, u64)], floats: &[(usize, f32)]) -> Vec<u8> {
    let mut out = vec![0; size];
    for (at, v) in whole {
        out[*at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    for (at, v) in floats {
        out[*at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

/// A colour matrix below all the levels that choose it. A reference is a count and an id.
fn colours() -> Vec<u8> {
    let any = [(0, 1.0), (8, 900.0), (16, 1.0), (24, 200.0)];
    let matrix: Vec<(usize, f32)> = (0..9).map(|i| (16 + 4 * i, if i % 4 == 0 { 1.0 } else { 0.0 })).collect();
    let symbols = [
        (1, "cc13_ipe", 0, record(144, &[(0, 1), (16 * 8, 1), (17 * 8, 2)], &[])),
        (2, "mod_cc13_drc_gain_data", -1, record(32, &[(16, 1), (24, 3)], &any[..2])),
        (3, "mod_cc13_hdr_aec_data", -1, record(64, &[(48, 1), (56, 4)], &[])),
        (4, "mod_cc13_led_idx_data", -1, record(24, &[(8, 1), (16, 5)], &[])),
        (5, "mod_cc13_aec_data", -1, record(48, &[(32, 1), (40, 6)], &any)),
        (6, "mod_cc13_cct_data", -1, record(72, &[], &[&[(0, 1.0), (8, 9000.0)], &matrix[..]].concat())),
    ];
    blob(&symbols, &[(0, 0, 0, 0)])
}

fn everything(data: &[u8]) -> usize {
    let Ok(blob) = Blob::parse(data) else { return 0 };
    let files = Files::new();
    let trees = CAMERAS.iter().flat_map(|camera| trees(camera, &blob, &files, None, None));
    trees.filter(|(_, tree)| tree.is_ok()).count() + usize::from(ipe::cc13(&blob, 0, false).is_ok())
}

#[test]
fn reads_a_matrix() {
    let data = colours();
    let mut out = vec![];
    ipe::cc13(&Blob::parse(&data).unwrap(), 0, false).unwrap().write(&mut out);
    parfocal_pipeline::check_stock_tuning(&out).unwrap();
}

#[test]
fn damaged_tuning_is_an_error() {
    let data = colours();
    assert_eq!(everything(&data), 1);
    for size in 0..data.len() {
        assert_eq!(everything(&data[..size]), 0);
        // With a header that fits what is left.
        let mut cut = data[..size].to_vec();
        if size >= 32 {
            cut[28..32].copy_from_slice(&(size as u32).to_le_bytes());
            assert_eq!(everything(&cut), 0);
        }
    }
    for at in 0..data.len() {
        for value in [0, 1, 0x7f, 0xff] {
            let mut bad = data.clone();
            bad[at] = value;
            everything(&bad);
        }
    }
}

#[test]
fn stock_takes_the_deepest_use_case_that_has_the_module() {
    let modules = [(1, "a", 0), (2, "a", 2), (3, "b", 3)].map(|(id, name, mode)| (id, name, mode, vec![0; 8]));
    // Sensor mode 1, in it use case 2, and in that a group of modules with the same kind.
    let cases = [(0, 0, 0, 0), (1, 1 | (1 << 16), 0, 0), (2, 2 | (2 << 16), 0, 1), (3, 2 | (2 << 16), 0, 2)];
    let data = blob(&modules, &cases);
    let blob = Blob::parse(&data).unwrap();
    assert_eq!(blob.node("a", [1, 2, 0, 0, 0, 0]), Ok(2));
    assert_eq!(blob.node("a", [1, 3, 0, 0, 0, 0]), Ok(0));
    assert_eq!(blob.node("b", [1, 2, 0, 0, 0, 0]), Ok(3));
    assert!(blob.node("b", [1, 3, 0, 0, 0, 0]).is_err());
}

#[test]
fn use_cases_in_a_circle() {
    let data = blob(&[], &[(0, 0, 0, 0), (1, 1, 0, 2), (2, 1, 0, 1)]);
    assert!(Blob::parse(&data).is_err());
}

/// `super` with one partition of these pieces: length, kind, start, disk.
fn partitions(name: &str, pieces: &[(u64, u32, u64, u32)]) -> Vec<u8> {
    let mut out = vec![0; 12288 + 4096];
    let mut put = |at: usize, values: &[u32]| {
        for (i, v) in values.iter().enumerate() {
            out[at + 4 * i..][..4].copy_from_slice(&v.to_le_bytes());
        }
    };
    put(4096, &[0x616c_4467, 52]);
    put(4096 + 40, &[4096, 2, 4096]);
    let (head, n) = (12288, pieces.len() as u32);
    put(head, &[0x414c_5030, 10, 128]);
    put(head + 80, &[0, 1, 52, 52, n, 24]);
    put(head + 116, &[52 + 24 * n, 1, 64]);
    put(head + 128 + 36, &[1, 0, n]);
    for (i, (length, kind, from, source)) in pieces.iter().enumerate() {
        let halves = |v: u64| [v as u32, (v >> 32) as u32];
        let [a, b] = [halves(*length), halves(*from)];
        put(head + 180 + 24 * i, &[a[0], a[1], *kind, b[0], b[1], *source]);
    }
    let disk = head + 180 + 24 * pieces.len();
    put(disk, &[2048, 0, 0, 0, 1 << 21, 0]);
    out[head + 128..][..name.len()].copy_from_slice(name.as_bytes());
    out
}

#[test]
fn finds_the_partition() {
    let table = |name, pieces: &[_]| mapping(&mut Cursor::new(partitions(name, pieces)), "/dev/x");
    let good = table("vendor_a", &[(8, 0, 2048, 0), (16, 0, 2100, 0)]).unwrap();
    assert_eq!(good, "0 8 linear /dev/x 2048\n8 16 linear /dev/x 2100\n");
    assert!(table("system", &[(8, 0, 2048, 0)]).is_err());
    assert!(table("vendor", &[]).is_err());
    // Before the first usable sector, behind the last, past 64 bits, zeros, another disk, nothing.
    for bad in [(8, 0, 0, 0), (8, 0, 4090, 0), (8, 0, u64::MAX, 0), (8, 1, 2048, 0), (8, 0, 2048, 1), (0, 0, 2048, 0)] {
        assert!(table("vendor", &[bad]).is_err(), "{bad:?}");
    }
}

#[test]
fn damaged_partitions_are_an_error() {
    let data = partitions("vendor", &[(8, 0, 2048, 0)]);
    for size in (0..12288 + 128).step_by(61) {
        assert!(mapping(&mut Cursor::new(&data[..size]), "").is_err());
    }
    for at in (4096..4160).chain(12288..12288 + 270) {
        for value in [0, 1, 0x7f, 0xff] {
            let mut bad = data.clone();
            bad[at] = value;
            let _ = mapping(&mut Cursor::new(bad), "");
        }
    }
}

const LAYOUT: Layout = Layout { place: Place::Eeprom, shading: 8, name: 0, parts: &[(0, 8 + 1 + 4 * 14)] };

/// Memory of a module with 5 x 3 points that lets half of the light through away from the centre,
/// and a library with the kind of module "LEN01", without shading, behind another one.
fn module() -> (Vec<u8>, Vec<u8>) {
    let mut memory = b"LEN01\0\0\0\0".to_vec();
    memory.extend([128; 4 * 14]);
    memory.extend(library::crc32(&memory).to_le_bytes());
    let mut library = b"\0LEN00\0LEN01\0\0".to_vec();
    for edge in [1000u16, 4095] {
        library.extend((0..884).flat_map(|i| if i % 221 == 110 { 4095 } else { edge }.to_le_bytes()));
        library.extend([0; 2]);
    }
    library.extend([0; 8 * 60 + 8]);
    (memory, library)
}

#[test]
fn shading_of_a_module() {
    let (memory, library) = module();
    let shading = library::module_shading(&memory, &LAYOUT, &library).unwrap();
    assert_eq!((shading.len(), shading[0], shading[110], shading[883]), (884, 2047, 4095, 2047));
}

#[test]
fn damaged_modules_are_an_error() {
    let (memory, library) = module();
    for size in 0..memory.len() {
        assert!(library::module_shading(&memory[..size], &LAYOUT, &library).is_err());
    }
    for at in 0..memory.len() {
        let mut bad = memory.clone();
        bad[at] ^= 1;
        assert!(library::module_shading(&bad, &LAYOUT, &library).is_err());
    }
    for size in (0..library.len()).step_by(7) {
        let _ = library::module_shading(&memory, &LAYOUT, &library[..size]);
        assert!(library::lens(&library[..size]).is_err());
        assert!(library::choice(&library[..size], "LEN01", true, REAR_HDR).is_err());
    }
}

#[test]
fn a_table_for_the_lens() {
    let axis =
        |across: bool| (0..33 * 33).map(move |i| (if across { i % 33 * 126 } else { i / 33 * 189 }) as f32 * 0.5);
    let table: Vec<u8> = axis(true).map(|v| v * 2.0).chain(axis(false)).flat_map(f32::to_le_bytes).collect();
    let good = [&[0; 20][..], &table, &[0; 3]].concat();
    assert!(library::lens(&good).is_ok());
    assert!(library::lens(&good[..20 + table.len() - 1]).is_err());

    // Without the library, a later import takes it from the earlier tree.
    let mut tree = vec![];
    map([("lens", library::lens(&good).unwrap())]).write(&mut tree);
    let Some(Value::List(kept)) = earlier_lens(&tree) else { panic!("no lens") };
    assert_eq!(kept.len(), 2 * 33 * 33);
    assert!(earlier_lens(&tree[..tree.len() - 1]).is_none());
}

fn directory(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("parfocal-import-{name}-{}", std::process::id()));
    fs::create_dir_all(path.join("tuning")).unwrap();
    path
}

#[test]
fn says_what_is_missing_and_leaves_nothing() {
    let (from, data) = (directory("from"), directory("data"));
    fs::create_dir_all(from.join("vendor/lib64/camera")).unwrap();
    fs::write(from.join("vendor/lib64/camera/com.samsung.tuned.lsi_s5kgw1p.bin"), colours()).unwrap();
    fs::write(from.join("com.samsung.tuned.sony_imx616.bin"), b"QTI").unwrap();
    let mut out = vec![];
    assert!(run(&mut out, Some(&from), &data).is_err());
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("MISSING samsung,s5kgw1p-photo.tree: the tuning has no"), "{out}");
    assert!(out.contains("MISSING com.samsung.tuned.sony_imx616.bin: this is not"), "{out}");
    assert!(out.contains("MISSING com.samsung.tuned.lsi_gc5035.bin: Android does not have it"), "{out}");
    assert_eq!(fs::read_dir(data.join("tuning")).unwrap().count(), 0);
    fs::remove_dir_all(from).unwrap();
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn files_are_complete_or_absent() {
    let data = directory("save");
    save(&data, "x", b"new").unwrap();
    assert_eq!(fs::read(data.join("x")).unwrap(), b"new");
    assert_eq!(fs::metadata(data.join("x")).unwrap().mode() & 0o137, 0);
    // A directory is in the way.
    assert!(save(&data, "tuning", b"new").is_err());
    assert_eq!(fs::read_dir(&data).unwrap().count(), 2);
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_second_import_replaces_the_first() {
    let public = "# A sensor.\nbit_depth = 10\n";
    let first = format!("shading_light = [1, 2]\n{public}\n# From stock Android, private.\n[[colour_matrix]]\n");
    assert_eq!(toml::public(&first), public);
    assert_eq!(toml::public(&format!("# Not measured yet: lens_shading.\n{public}")), public);
}

#[test]
fn the_public_files_leave_room_for_the_import() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/tuning");
    for camera in CAMERAS {
        let public = toml::public(&fs::read_to_string(folder.join(format!("{}.toml", camera.tuning))).unwrap());
        let own = Tuning::parse(&public).unwrap();
        assert!(own.exposure.is_some() && !measured(&own, camera), "{}", camera.name);
    }
}
