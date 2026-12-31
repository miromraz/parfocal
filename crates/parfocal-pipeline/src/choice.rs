//! Which photo the original camera app would take, decided for each frame of the viewfinder.
//! A photo gets the decision of the last frame before it.

use crate::{
    developer::Kind,
    stock::{Refused, Tree},
    Result,
};

/// What the user asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Wish {
    /// High dynamic range where the scene needs it, and several frames where it is dark.
    #[default]
    Automatic,
    HighDynamicRange,
    /// Never high dynamic range.
    Plain,
    Night,
}

/// A frame of the viewfinder.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scene {
    /// See [`light_index`](parfocal_3a::light_index).
    pub lux: f32,
    /// The gain that noise filters should count with.
    pub gain: f32,
    /// How many times longer the shadows are exposed than the highlights.
    pub contrast: f32,
    /// How many cells of a grid of 16 by 16 are brighter than 120 of 255, and their mean
    /// brightness. `None` while the exposure changes: then the last decision about high
    /// dynamic range stays.
    pub bright: Option<(u32, u32)>,
    /// 1 shows all that the camera sees.
    pub zoom: f32,
}

/// For each picture a brightness correction and the number of equal raw frames.
type Pictures = Vec<(Option<f32>, usize)>;

/// The raw frames that a photo needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub kind: Kind,
    /// Take the newest frames from before the shutter. Without it, take new ones.
    pub before: bool,
    /// The scene has more range than one exposure, also when nobody wants more of them.
    pub wide: bool,
    /// What the user corrected, in stops. The libraries want to know it for each picture, too.
    pub correction: f32,
    /// The pictures to merge, in the order that the libraries expect.
    pub(crate) pictures: Pictures,
}

impl Plan {
    pub fn single() -> Self {
        Self::equal(Kind::Single, 1)
    }

    /// Several raw frames with the same exposure.
    pub fn equal(kind: Kind, count: usize) -> Self {
        Self { kind, before: false, wide: false, correction: 0.0, pictures: vec![(None, count)] }
    }

    /// How to expose each raw frame, in the order to take them. A number is a correction in
    /// stops of the exposure for photos, with that of the user. `None` stands for the exposure
    /// of the viewfinder. The time and gain for both come from the exposure control.
    pub fn exposures(&self) -> Vec<Option<f32>> {
        let frames = |i: usize| std::iter::repeat_n(self.stops(i), self.pictures[i].1);
        self.order().into_iter().flat_map(frames).collect()
    }

    pub(crate) fn stops(&self, picture: usize) -> Option<f32> {
        self.pictures[picture].0.map(|stops| stops + self.correction)
    }

    /// The numbers of the pictures in the order to take them: equal ones follow each other,
    /// because the sensor needs some frames for each change.
    pub(crate) fn order(&self) -> Vec<usize> {
        let mut order: Vec<_> = (0..self.pictures.len()).collect();
        order.sort_by_key(|i| self.pictures[*i].0.unwrap_or(0.0) != 0.0);
        order
    }
}

/// Follows the viewfinder of one camera.
#[derive(Debug)]
pub struct Choice {
    frames: Vec<Row>,
    hdr: Vec<Row>,
    /// Without looking at the scene.
    always_hdr: bool,
    night: Vec<Row>,
    /// Limits of the light, and for each range of it the contrast, and the number of bright
    /// cells at a brightness of 120 and of 150. The last row is for the dark.
    limits: Vec<[f32; 4]>,
    pictures: Vec<(u32, Pictures)>,
    /// What the original calls the zoom when it shows all that the camera sees. It counts that
    /// of an ultra-wide camera from 0.5.
    whole: f32,
    /// The scene has more range than one exposure.
    wide: bool,
    /// The same without what the user asked for.
    seen_wide: bool,
    night_mode: bool,
}

/// A photo type for a range of the light, or of the gain, and of the zoom in hundredths.
#[derive(Debug)]
struct Row {
    by_gain: bool,
    range: [f32; 2],
    zoom: [u32; 2],
    kind: u32,
}

impl Choice {
    /// `merged` is the content of `NAME-photo-merged.tree`.
    pub fn new(merged: &[u8]) -> Result<Self> {
        let tree = Tree::parse(merged)?;
        let tree = tree.get("choice")?;
        let rows = |name| tree.get(name)?.items().iter().map(Row::read).collect::<Result<_>>();
        let limits = tree.get("limits")?.items().iter().map(numbers).collect::<Result<Vec<_>>>()?;
        if limits.is_empty() {
            return Err(Refused("the choice of photos lacks its limits".into()).into());
        }
        let picture = |node: &Tree| {
            let [stop, count] = numbers(node)?;
            Ok((Some(stop), count as usize))
        };
        let pictures = |node: &Tree| {
            let kind = node.item(0)?.number()? as u32;
            Ok((kind, node.item(1)?.items().iter().map(picture).collect::<Result<_>>()?))
        };
        let frames: Vec<Row> = rows("frames")?;
        Ok(Self {
            whole: frames.iter().map(|row| row.zoom[0]).min().unwrap_or(100) as f32 / 100.0,
            frames,
            hdr: rows("hdr")?,
            always_hdr: tree.get("always_hdr")?.number()? != 0.0,
            night: rows("night")?,
            limits,
            pictures: tree.get("pictures")?.items().iter().map(pictures).collect::<Result<_>>()?,
            wide: false,
            seen_wide: false,
            night_mode: false,
        })
    }

    /// The photo that the original would take after this frame. The same frame again with
    /// another wish does no harm.
    pub fn frame(&mut self, scene: &Scene, wish: Wish) -> Plan {
        let scene = Scene { zoom: scene.zoom * self.whole, ..*scene };
        let kind = self.kind(&scene, wish).unwrap_or(0);
        Plan { wide: self.seen_wide, ..self.plan(kind, &scene) }
    }
}

impl Choice {
    /// Its number in the original: what it is, times 16, and the number of raw frames.
    fn kind(&mut self, scene: &Scene, wish: Wish) -> Option<u32> {
        let night_mode = wish == Wish::Night;
        if night_mode != self.night_mode {
            (self.night_mode, self.wide) = (night_mode, false);
        }
        if night_mode {
            if let Some(kind) = find(&self.night, scene).filter(|kind| *kind != 0) {
                return Some(kind);
            }
        }
        if let Some((count, mean)) = scene.bright {
            self.wide = self.is_wide(scene, count, mean);
            self.seen_wide = self.wide;
        }
        match wish {
            Wish::Plain => self.wide = false,
            Wish::HighDynamicRange => self.wide = true,
            Wish::Automatic | Wish::Night => {}
        }
        let hdr = self.wide || self.always_hdr && wish != Wish::Plain;
        hdr.then(|| find(&self.hdr, scene)).flatten().or_else(|| find(&self.frames, scene))
    }

    fn is_wide(&self, scene: &Scene, count: u32, mean: u32) -> bool {
        let limits = self.limits.iter().find(|row| scene.lux < row[0]).unwrap_or(&self.limits[self.limits.len() - 1]);
        let [_, contrast, at_120, at_150] = *limits;
        let mut cells = (at_120 + (mean as f32 - 120.0) * ((at_150 - at_120) / 30.0)).max(5.0);
        // Not back and forth at the limit.
        if !self.wide {
            cells += 5.0;
        }
        scene.contrast > contrast || count > cells as u32
    }

    fn plan(&self, kind: u32, scene: &Scene) -> Plan {
        let equal = |kind: u32| {
            let count = (kind & 15) as usize;
            match kind >> 4 {
                // The original asks for new frames with the exposure of a photo, which can be longer than that of the
                // viewfinder and then needs less gain.
                5 => Plan { pictures: vec![(Some(0.0), count)], ..Plan::equal(Kind::Merged, count) },
                8 => Plan { before: true, ..Plan::equal(Kind::Merged, count) },
                11 => Plan::equal(Kind::Night, count),
                _ => Plan::single(),
            }
        };
        let hdr = match kind >> 4 {
            6 => Kind::Hdr,
            10 => Kind::LowLightHdr,
            _ => return equal(kind),
        };
        // ponytail: the front camera in the dark has no list, so it merges equal frames. The
        // original has one, but nobody has seen how it takes the pictures.
        match self.pictures.iter().find(|(k, _)| *k == kind) {
            Some((_, pictures)) => Plan { pictures: pictures.clone(), ..Plan::equal(hdr, 0) },
            None => equal(find(&self.frames, scene).unwrap_or(0)),
        }
    }
}

impl Row {
    fn read(node: &Tree) -> Result<Self> {
        let [by_gain, low, high, wide, narrow, kind] = numbers(node)?;
        Ok(Self { by_gain: by_gain != 0.0, range: [low, high], zoom: [wide as u32, narrow as u32], kind: kind as u32 })
    }
}

fn find(rows: &[Row], scene: &Scene) -> Option<u32> {
    let zoom = (scene.zoom * 100.0) as u32;
    let fits = |row: &&Row| {
        let light = if row.by_gain { scene.gain } else { scene.lux };
        (row.range[0]..row.range[1]).contains(&light) && (row.zoom[0]..row.zoom[1]).contains(&zoom)
    };
    rows.iter().find(fits).map(|row| row.kind)
}

fn numbers<const N: usize>(node: &Tree) -> Result<[f32; N]> {
    let numbers: Vec<f32> = node.numbers()?.into_iter().map(|v| v as f32).collect();
    Ok(numbers.try_into().map_err(|_| Refused("a row for the choice of photos has another length".into()))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs};

    fn choice() -> Choice {
        let row = |range, zoom, kind| Row { by_gain: false, range, zoom, kind };
        let all = [0, 1000];
        Choice {
            frames: vec![
                row([300.0, 400.0], [100, 101], 0x53),
                row([400.0, 900.0], [100, 101], 0x85),
                row([0.0, 900.0], [101, 1000], 0x53),
            ],
            hdr: vec![row([0.0, 400.0], all, 0x63), row([400.0, 900.0], all, 0xa2)],
            always_hdr: false,
            night: vec![row([350.0, 900.0], all, 0xbc)],
            limits: vec![[300.0, 1.5, 60.0, 20.0], [900.0, 2.5, 60.0, 20.0]],
            pictures: vec![(0x63, vec![(Some(0.0), 1), (Some(-2.0), 1), (Some(0.0), 3)])],
            whole: 1.0,
            wide: false,
            seen_wide: false,
            night_mode: false,
        }
    }

    #[test]
    fn dark_scenes_get_more_frames() {
        let mut choice = choice();
        let mut plan =
            |lux, zoom, wish| choice.frame(&Scene { lux, gain: 1.0, contrast: 1.0, bright: Some((0, 0)), zoom }, wish);
        let merged = Plan { pictures: vec![(Some(0.0), 3)], ..Plan::equal(Kind::Merged, 3) };
        assert_eq!(plan(200.0, 1.0, Wish::Automatic), Plan::single());
        assert_eq!(plan(300.0, 1.0, Wish::Automatic), merged);
        assert_eq!(plan(200.0, 2.0, Wish::Automatic), merged);
        assert_eq!(merged.exposures(), [Some(0.0); 3]);
        assert_eq!(plan(400.0, 1.0, Wish::Automatic), Plan { before: true, ..Plan::equal(Kind::Merged, 5) });
        assert_eq!(plan(400.0, 1.0, Wish::Night), Plan::equal(Kind::Night, 12));
        assert_eq!(plan(200.0, 1.0, Wish::Night), Plan::single());
        // There is no list for high dynamic range in this light.
        assert_eq!(plan(400.0, 1.0, Wish::HighDynamicRange).kind, Kind::Merged);
        let hdr = plan(200.0, 1.0, Wish::HighDynamicRange);
        assert_eq!((hdr.kind, hdr.order()), (Kind::Hdr, vec![0, 2, 1]));
        assert_eq!(hdr.exposures(), [0.0, 0.0, 0.0, 0.0, -2.0].map(Some));
        let darker = Plan { correction: -1.0, ..hdr };
        assert_eq!((darker.order(), darker.stops(1)), (vec![0, 2, 1], Some(-3.0)));
        assert_eq!(darker.exposures(), [-1.0, -1.0, -1.0, -1.0, -3.0].map(Some));
    }

    #[test]
    fn an_ultra_wide_camera_counts_from_half() {
        let frames = vec![Row { by_gain: false, range: [0.0, 900.0], zoom: [50, 100], kind: 0x55 }];
        let mut choice = Choice { frames, whole: 0.5, ..choice() };
        let mut merges = |zoom| {
            let scene = Scene { lux: 500.0, gain: 1.0, contrast: 1.0, bright: None, zoom };
            choice.frame(&scene, Wish::Plain).kind == Kind::Merged
        };
        assert!(merges(1.0) && merges(1.9) && !merges(2.0));
    }

    #[test]
    fn bright_parts_ask_for_high_dynamic_range() {
        let mut choice = choice();
        let scene = Scene { lux: 200.0, gain: 1.0, contrast: 1.0, bright: Some((65, 120)), zoom: 1.0 };
        let mut hdr =
            |contrast, bright, wish| choice.frame(&Scene { contrast, bright, ..scene }, wish).kind == Kind::Hdr;
        assert!(!hdr(1.0, Some((65, 120)), Wish::Automatic));
        assert!(hdr(1.0, Some((66, 120)), Wish::Automatic));
        // It stays until there are clearly fewer, and while nobody knows.
        assert!(hdr(1.0, Some((61, 120)), Wish::Automatic) && hdr(1.0, None, Wish::Automatic));
        assert!(!hdr(1.0, Some((60, 120)), Wish::Automatic));
        assert!(hdr(1.0, Some((26, 150)), Wish::Automatic));
        assert!(!hdr(1.0, Some((26, 150)), Wish::Plain));
        let mut wide = |bright, wish| choice.frame(&Scene { bright: Some(bright), ..scene }, wish).wide;
        assert!(wide((26, 150), Wish::Plain) && !wide((0, 0), Wish::HighDynamicRange), "whatever the user wants");
        let mut hdr =
            |contrast, bright, wish| choice.frame(&Scene { contrast, bright, ..scene }, wish).kind == Kind::Hdr;
        assert!(!hdr(1.5, Some((0, 0)), Wish::Automatic) && hdr(1.6, Some((0, 0)), Wish::Automatic));
    }

    /// The lines are written by `choice_check.py` of the private tools: the light, the wish and
    /// the number of the photo type that the original chose.
    #[test]
    #[ignore = "needs the tuning, and decisions of the original"]
    fn chooses_like_the_original() {
        let root = env::var("PARFOCAL_CHOICE").expect("PARFOCAL_CHOICE has to name the decisions");
        for camera in fs::read_dir(root).unwrap() {
            let camera = camera.unwrap().path();
            let mut choice = Choice::new(&fs::read(camera.join("tree")).unwrap()).unwrap();
            let lines = fs::read_to_string(camera.join("lines")).unwrap();
            let mut wrong = 0;
            for line in lines.lines() {
                let v: Vec<f32> = line.split(' ').map(|v| v.parse().unwrap()).collect();
                let [lux, gain, contrast, count, mean, measured, zoom, wish, expected] = v[..] else {
                    panic!("{line}")
                };
                let bright = (measured != 0.0).then_some((count as u32, mean as u32));
                let wish = [Wish::Plain, Wish::HighDynamicRange, Wish::Automatic, Wish::Night][wish as usize];
                let scene = Scene { lux, gain, contrast, bright, zoom };
                wrong += usize::from(choice.kind(&scene, wish).unwrap_or(0) != expected as u32);
            }
            println!("{}: {} decisions, {wrong} different", camera.display(), lines.lines().count());
            assert!(wrong == 0 && !lines.is_empty());
        }
    }
}
