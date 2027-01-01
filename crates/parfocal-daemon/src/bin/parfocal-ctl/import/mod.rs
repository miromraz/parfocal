//! `import-stock`: makes parfocal's private tuning from the files of the Android on this phone.

mod android;
mod chromatix;
mod ipe;
mod library;
mod live;
mod memory;
mod photo;
#[cfg(test)]
mod tests;
mod toml;

use android::Files;
use chromatix::{map, Blob, Result, Selectors, Value};
use library::Layout;
use live::Kind;
use memory::Place;
use parfocal_3a::Tuning;
use parfocal_pipeline::Tree;
use photo::Colours;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{chown, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

const EXPOSURE: &str = "com.wrapper.stats.aec.so";
const LENS: &str = "libswldc_capture_core.camera.samsung.so";
const MODULES: &str = "libsec2qc_conversion.so";

struct Camera {
    name: &'static str,
    /// Of `com.samsung.tuned.NAME.bin`.
    file: &'static str,
    tuning: &'static str,
    size: [u32; 2],
    streams: &'static [(&'static str, Selectors, Selectors)],
    /// A light index at which the colours are those for a lit room, which the GPU takes in any light. None: no colours.
    indoor: Option<f32>,
    /// In how much light stock takes photos with all pixels.
    full: Option<(&'static str, f64)>,
    merged: Option<Merged>,
    module: Option<Layout>,
}

struct Merged {
    /// The camera in com.wrapper.stats.aec.so.
    name: &'static str,
    /// The camera's number in the photo library, and the ISO value at gain 1, measured in stock's manual mode.
    helper: (u32, Value),
    hdr: &'static [(u16, &'static [Option<i8>])],
}

/// The pictures of HDR photos in stops, recorded from stock, None for the one merged from several frames.
const REAR_HDR: &[(u16, &[Option<i8>])] =
    &[(0x63, &[Some(0), Some(-2), Some(1), None]), (0xa2, &[Some(0), Some(-3), None])];
const FRONT_HDR: &[(u16, &[Option<i8>])] = &[(0x63, &[None, Some(-2)])];

// Samsung's camera app asks for these, read from com.samsung.chi.override.so and recorded.
const PREVIEW: Selectors = [1, 0, 1, 0, 0, 0];
const VIDEO: Selectors = [1, 2, 4, 0, 0, 0];
const VIDEO_4K: Selectors = [1, 2, 2, 0, 0, 0];
const VIDEO_60: Selectors = [3, 2, 13, 0, 0, 0];
const VIDEO_HDR: Selectors = [10, 2, 4, 0, 0, 0];
const SUPERSTEADY: Selectors = [1, 2, 17, 0, 0, 0];
const SLOW: Selectors = [5, 2, 14, 0, 0, 0];

const CAMERAS: &[Camera] = &[
    Camera {
        name: "main",
        file: "lsi_s5kgw1p",
        tuning: "samsung,s5kgw1p",
        size: [4624, 3468],
        indoor: Some(350.0),
        streams: &[
            ("", PREVIEW, PREVIEW),
            ("-video", VIDEO, VIDEO),
            ("-video4k", VIDEO_4K, VIDEO_4K),
            ("-video60", VIDEO_60, VIDEO_60),
            // Slow motion runs without the second processor, and its noise filter has an unknown form there.
            ("-slow", SLOW, VIDEO_60),
        ],
        full: Some(("below_lux", 380.0)),
        merged: Some(Merged { name: "GW1P", helper: (0, Value::Float(26.337)), hdr: REAR_HDR }),
        module: Some(Layout {
            place: Place::Eeprom,
            shading: 0x2d70,
            name: 0x6e,
            parts: &[(0, 0xfc), (0x2d50, 0x1c), (0x2d70, 0x3fc)],
        }),
    },
    Camera {
        name: "ultra-wide",
        file: "lsi_s5k3l6",
        tuning: "samsung,s5k3l6xx",
        size: [4000, 3000],
        indoor: Some(270.0),
        streams: &[("", PREVIEW, PREVIEW), ("-video", VIDEO, VIDEO), ("-supersteady", SUPERSTEADY, SUPERSTEADY)],
        full: None,
        merged: Some(Merged { name: "ULTRA WIDE", helper: (1, Value::Int(55)), hdr: REAR_HDR }),
        module: Some(Layout { place: Place::S5k3l6, shading: 0x5f, name: 0x0e, parts: &[(4, 0x4c), (0x54, 0x108)] }),
    },
    Camera {
        name: "front",
        file: "sony_imx616",
        tuning: "sony,imx616",
        size: [3264, 2448],
        indoor: Some(350.0),
        streams: &[
            ("", PREVIEW, PREVIEW),
            ("-video", VIDEO, VIDEO),
            ("-video4k", VIDEO_4K, VIDEO_4K),
            ("-video60", VIDEO_60, VIDEO_60),
            ("-videohdr", VIDEO_HDR, VIDEO_HDR),
            ("-slow", SLOW, SLOW),
        ],
        full: Some(("below_gain", 2.0)),
        merged: Some(Merged { name: "FRONT", helper: (2, Value::Int(37)), hdr: FRONT_HDR }),
        module: Some(Layout { place: Place::Eeprom, shading: 0x830, name: 0x1e, parts: &[(0, 0x7c), (0x820, 0x40c)] }),
    },
    Camera {
        name: "macro",
        file: "lsi_gc5035_macro",
        tuning: "galaxycore,gc5035-macro",
        size: [2576, 1932],
        indoor: Some(300.0),
        streams: &[("", PREVIEW, PREVIEW), ("-video", VIDEO, VIDEO)],
        full: None,
        merged: Some(Merged { name: "MACRO", helper: (3, Value::Int(50)), hdr: REAR_HDR }),
        module: Some(Layout { place: Place::Gc5035, shading: 0x64, name: 0x0e, parts: &[(4, 0x4c), (0x54, 0xa0)] }),
    },
    Camera {
        name: "depth",
        file: "lsi_gc5035",
        tuning: "galaxycore,gc5035",
        size: [2576, 1932],
        indoor: None,
        streams: &[("", PREVIEW, PREVIEW)],
        full: None,
        merged: None,
        module: None,
    },
];

/// All trees of a camera, with the names of their files.
fn trees(
    camera: &Camera,
    blob: &Blob,
    files: &Files,
    lens: Option<Value>,
    module: Option<&[u16]>,
) -> Vec<(String, Result<Value>)> {
    let library = |name: &str| files.get(name).ok_or_else(|| format!("{name} is missing"));
    let (kind, colours) = match camera.name {
        "main" => (Kind::Main, Colours::Flash),
        "depth" => (Kind::Grey, Colours::Grey),
        _ => (Kind::Other, Colours::Joined),
    };
    let stream = |(suffix, case, second): &(&str, Selectors, Selectors)| {
        (suffix.to_string(), live::export(blob, *case, *second, camera.size, module, kind))
    };
    let mut out: Vec<_> = camera.streams.iter().map(stream).collect();
    let single = photo::single(blob, camera.size, false, colours, module).map(|mut tree| {
        if let Some(table) = lens {
            tree.push("lens", table);
        }
        tree
    });
    out.push(("-photo".into(), single));
    if let Some((limit, value)) = camera.full {
        let full = photo::single(blob, camera.size, true, Colours::Separate, module).map(|mut tree| {
            tree.push(limit, value);
            tree
        });
        out.push(("-photo-full".into(), full));
    }
    if let Some(merged) = &camera.merged {
        let tree = || {
            let choice = library::choice(library(EXPOSURE)?, merged.name, camera.name != "macro", merged.hdr)?;
            let helper = map([("camera", merged.helper.0.into()), ("iso", merged.helper.1.clone())]);
            let parts = photo::merged(blob, camera.size, colours, module)?;
            Ok(map([("choice", choice), ("helper", helper)].into_iter().chain(parts)))
        };
        out.push(("-photo-merged".into(), tree()));
    }
    out
}

/// How the lens bends straight lines, from Android or else from the tree of an earlier import. None if stock does not
/// correct that.
fn lens(camera: &Camera, files: &Files, folder: &Path) -> Option<Result<Value>> {
    let library = || library::lens(files.get(LENS).ok_or_else(|| format!("{LENS} is missing"))?);
    let earlier = || earlier_lens(&fs::read(folder.join(format!("{}-photo.tree", camera.tuning))).ok()?);
    (camera.name == "ultra-wide").then(|| library().or_else(|e| earlier().ok_or(e)))
}

fn earlier_lens(tree: &[u8]) -> Option<Value> {
    let number = |node: &Tree| if let Tree::Number(value) = node { Some(Value::Float(*value)) } else { None };
    let table = Tree::parse(tree).ok()?.member("lens")?.items().iter().map(number).collect::<Option<Vec<_>>>()?;
    (!table.is_empty()).then_some(Value::List(table))
}

/// The shading of this one module. None if this kind of camera has no such thing.
fn module(camera: &Camera, files: &Files) -> Option<Result<Vec<u16>>> {
    let layout = camera.module.as_ref()?;
    let shading = || {
        let library = files.get(MODULES).ok_or_else(|| format!("{MODULES} is missing"))?;
        library::module_shading(&memory::read(layout)?, layout, library)
    };
    Some(shading())
}

pub fn run(out: &mut impl Write, from: Option<&Path>, data: &Path) -> super::Result<bool> {
    let folder = data.join("tuning");
    let tuned = |camera: &Camera| format!("com.samsung.tuned.{}.bin", camera.file);
    let names: Vec<String> = CAMERAS.iter().map(tuned).chain([EXPOSURE, LENS, MODULES].map(String::from)).collect();
    let files = match from {
        Some(directory) => android::from_directory(directory, &names)?,
        None => android::from_phone(&names)?,
    };
    let (mut complete, mut made) = (true, false);
    for camera in CAMERAS {
        writeln!(out, "\n{} camera ({})", camera.name, camera.tuning)?;
        let mut missing = |out: &mut dyn Write, what: &str, why: &str| {
            complete = false;
            writeln!(out, "  MISSING {what}: {why}")
        };
        let blob = match files.get(&tuned(camera)).map(|data| Blob::parse(data)) {
            Some(Ok(blob)) => blob,
            Some(Err(e)) => {
                missing(out, &tuned(camera), &e)?;
                continue;
            }
            None => {
                missing(out, &tuned(camera), "Android does not have it")?;
                continue;
            }
        };
        let module = match module(camera, &files) {
            Some(Err(e)) => {
                missing(out, "the lens shading of this one camera", &format!("{e}. It gets that of a typical one"))?;
                None
            }
            Some(Ok(module)) => Some(module),
            None => None,
        };
        let lens = match lens(camera, &files, &folder) {
            Some(Err(e)) => {
                missing(out, "the correction of bent lines in photos", &e)?;
                None
            }
            Some(Ok(table)) => Some(table),
            None => None,
        };
        let name = format!("{}.toml", camera.tuning);
        match additions(&folder.join(&name), &blob, camera).and_then(|text| save(&folder, &name, text.as_bytes())) {
            Ok(()) => writeln!(out, "  {name}: colours, lens shading")?,
            Err(e) => missing(out, &name, &e)?,
        }
        for (suffix, tree) in trees(camera, &blob, &files, lens, module.as_deref()) {
            let name = format!("{}{suffix}.tree", camera.tuning);
            let saved = tree.and_then(|tree| {
                let mut bytes = vec![];
                tree.write(&mut bytes);
                parfocal_pipeline::check_stock_tuning(&bytes).map_err(|e| e.to_string())?;
                save(&folder, &name, &bytes)
            });
            match saved {
                Ok(()) => {
                    made = true;
                    writeln!(out, "  {name}")?
                }
                Err(e) => missing(out, &name, &e)?,
            }
        }
    }
    if !made {
        return Err("no tuning was made".into());
    }
    writeln!(
        out,
        "\nThe files are in {}. They belong to the manufacturer and are for this phone only: do not pass them on.\n\
         Nothing was sent anywhere. To use them: systemctl --user restart parfocald",
        folder.display()
    )?;
    Ok(complete)
}

fn measured(own: &Tuning, camera: &Camera) -> bool {
    (camera.indoor.is_some() && !own.colour_matrix.is_empty()) || own.measured_shading().is_some()
}

fn additions(path: &Path, blob: &Blob, camera: &Camera) -> Result<String> {
    let file = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let public = toml::public(&file);
    let own = Tuning::parse(&public).map_err(|e| e.to_string())?;
    if measured(&own, camera) {
        return Err("it has your own measurements, so it stays as it is".into());
    }
    let text = toml::extended(&public, blob, camera)?;
    Tuning::parse(&text).map_err(|e| e.to_string())?;
    Ok(text)
}

/// The file appears complete or not at all. Whoever may use the cameras may read it.
fn save(folder: &Path, name: &str, data: &[u8]) -> Result<()> {
    let (path, new) = (folder.join(name), folder.join(format!(".{name}.new")));
    let write = || {
        let mut file = fs::File::options().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
        file.write_all(data)?;
        let group = fs::metadata("/dev/media0").map(|m| m.gid());
        if group.and_then(|group| chown(&new, None, Some(group))).is_ok() {
            file.set_permissions(fs::Permissions::from_mode(0o640))?;
        }
        file.sync_all()?;
        fs::rename(&new, &path)
    };
    write().map_err(|e: io::Error| {
        let _ = fs::remove_file(&new);
        format!("cannot write {}: {e}", path.display())
    })
}
