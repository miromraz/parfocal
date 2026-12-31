//! All settings of the raw processor (BPS) for one photo. It takes the sensor's pixels, evens
//! out black, lens shading and broken pixels, removes noise and makes a colour picture.

use super::{
    colour::{exactly, lamp_ratio},
    ife::{black_offset, blend_curves, global_tone, rounded, CURVE},
    maths::{blend, pair_of, require},
    video::Controls,
    Refused, Result, ShadingMesh, Shot, Tree,
};

/// Control numbers of the driver's `qcom-icp-bps.h`.
const BLOCKS: u32 = 0x0098_0900 + 0x1340;
const WB: u32 = BLOCKS + 1;
const DEMUX: u32 = BLOCKS + 2;
const DEMOSAIC: u32 = BLOCKS + 3;
const CC: u32 = BLOCKS + 4;
const CST: u32 = BLOCKS + 5;
const LIN: u32 = BLOCKS + 6;
const GAMMA: u32 = BLOCKS + 7;
const LSC: u32 = BLOCKS + 8;
const BLS: u32 = BLOCKS + 9;
const GTM: u32 = BLOCKS + 10;
const ABF: u32 = BLOCKS + 11;
const PDPC: u32 = BLOCKS + 12;
const GIC: u32 = BLOCKS + 13;
const HNR: u32 = BLOCKS + 14;
const GIC_SCALE: u32 = BLOCKS + 15;
const GIC_RADIUS: u32 = BLOCKS + 16;
const MODULES_OFF: u32 = BLOCKS + 17;

/// In `BLOCKS` a bit stands for the control with the next number. Every driver has these:
const COMMON_BLOCKS: u32 = 0x3fff;
const GIC_SCALE_BLOCK: u32 = 1 << 14;
const GIC_RADIUS_BLOCK: u32 = 1 << 15;
/// In `MODULES_OFF`: the noise filter that is part of the green balance.
const GIC_NOISE: u32 = 1 << 14;

const WHITE: f64 = 16383.0;
/// Points of the lens shading in each direction, in the tuning and in the hardware.
const COLUMNS: usize = 17;
const ROWS: usize = 13;
const MESH: usize = COLUMNS * ROWS;

/// Light index, colour temperature, and how many times brighter the phone's lamp makes the scene.
pub(super) type ShadingLight = (f64, f64, f64);

fn shading_light(shot: &Shot) -> ShadingLight {
    (shot.lux, shot.temperature_k, shot.led)
}

/// The lens shading that `bps` uses for this light.
pub fn shading_mesh(tree: &Tree, shot: &Shot) -> Result<ShadingMesh> {
    let tree = tree.get("bps")?;
    let size: [f64; 2] = exactly(tree.get("size")?.numbers()?, "size of the picture")?;
    let size = size.map(|v| v as i64);
    let grid = Grid::of(size)?;
    let gains = grid.mesh(tree, shading_light(shot), size, 1)?;
    Ok(grid.with(gains))
}

/// Put other gains in the place of the lens shading of `bps`.
pub fn change_shading(controls: &mut Controls, gains: &[f32]) {
    for (_, data) in controls.iter_mut().filter(|(id, _)| *id == LSC) {
        *data = words(gains.iter().map(|gain| shading_gain(*gain)));
    }
}

/// The controls in the order in which they have to be set.
pub fn bps(tree: &Tree, shot: &Shot) -> Result<Controls> {
    bps_of(tree, shot, shot.contrast)
}

/// `exposures`: how much more light the longest exposure gets than the shortest. The contrast is
/// close to it, but not the same.
pub(super) fn bps_of(tree: &Tree, shot: &Shot, exposures: f64) -> Result<Controls> {
    let tree = tree.get("bps")?;
    let [red, green, blue] = shot.white_balance;
    let Shot { gain, lux, temperature_k: cct, contrast, digital_gain, .. } = *shot;
    let light = [gain, lux, cct, contrast, digital_gain, red, green, blue];
    require(light.iter().all(|v| *v > 0.0 && *v <= 65535.0), "a photo without a measured light")?;
    require((1.0..=511.875).contains(&gain) && cct >= 1.0, "gain or colour temperature")?;
    let size: [f64; 2] = exactly(tree.get("size")?.numbers()?, "size of the picture")?;
    require(size.iter().all(|v| (64.0..=16384.0).contains(v)), "size of the picture")?;
    let size = size.map(|v| v as i64);

    let by_gain = [("gain", gain)];
    let by_contrast = [("drc", contrast), ("gain", gain)];
    let curves = find(tree.get("lin")?, &[("gain", gain), ("cct", cct)], |a, b, ratio| {
        exactly(blend_curves(a, b, ratio)?, "linearization")
    })?;
    // Some cameras' tuning has the light index in place of the gain here.
    let brightness = |regions: &Tree| -> Result<_> {
        Ok(if regions.item(0)?.member("lux").is_some() { ("lux", lux) } else { ("gain", gain) })
    };
    let levels = tree.get("bls")?;
    let [level, thresholds @ ..]: [f64; 5] = find(levels, &[brightness(levels)?, ("cct", cct)], mixed)?;
    let (black, black_scale) = black_offset(level);
    let black_level =
        [words([black.into(), 0]), longs([black_scale]), words(thresholds.map(|v| (v as i64).min(16383)))];
    // Only 66 of these numbers count: the points of the curve and its strength.
    let tones: [f64; 90] = find(tree.get("gtm")?, &[("drc", contrast), ("lux", lux)], mixed)?;
    let raw_noise = find(tree.get("abf")?, &by_contrast, |a, b, ratio| {
        let mut region = mixed(a, b, ratio)?;
        // Steps of distance do not mix.
        if ratio != 1.0 {
            region[DISTANCES..DISTANCES + 18].copy_from_slice(&a[DISTANCES..DISTANCES + 18]);
        }
        Ok(region)
    })?;
    // Older drivers have no control for these two and use what the original has.
    let scale: Option<[f64; 4]> = tree.member("gic_scale").map(|scale| find(scale, &by_gain, mixed)).transpose()?;
    // Switches stay as they are until the next region starts.
    let switched = |a: &[f64; 1], b: &[f64; 1], ratio| Ok(if ratio == 1.0 { *b } else { *a });
    let noise_on = tree.member("gic_noise").map(|on| find(on, &by_gain, switched)).transpose()?;
    let dots = tree.get("pdpc")?;
    let light = [("drc", contrast), brightness(dots.item(0)?.get("v")?)?];
    let dots = find(dots, &light, |a, b, ratio| {
        let mut region = mixed(a, b, ratio)?;
        if ratio != 1.0 {
            region[9..11].copy_from_slice(&a[9..11]);
        }
        Ok(region)
    })?;
    let radius = tree.member("gic_radius").map(|_| fixed_bytes::<60>(tree, "gic_radius")).transpose()?;
    let off = tree.member("off").map_or(Ok(0.0), Tree::number)? as u32;
    let blocks = COMMON_BLOCKS
        | if scale.is_some() { GIC_SCALE_BLOCK } else { 0 }
        | if radius.is_some() { GIC_RADIUS_BLOCK } else { 0 };

    let off_by_gain = noise_on.map(|[on]| (MODULES_OFF, longs([if on as i64 == 0 { GIC_NOISE } else { 0 }])));
    let mut controls: Controls = off_by_gain.into_iter().collect();
    controls.extend([
        (WB, white_balance(shot)?),
        (DEMUX, stretch(digital_gain as f32, &curves, &numbers(tree, "reserve")?, black)?),
        (DEMOSAIC, fixed_bytes::<12>(tree, "demosaic")?),
        (CC, fixed_bytes::<28>(tree, "cc")?),
        (CST, fixed_bytes::<44>(tree, "cst")?),
        (LIN, linearize(&curves)),
        (GAMMA, gamma(&find(tree.get("gamma")?, &[("lux", lux)], mixed)?)),
        (LSC, words(Grid::of(size)?.shading(tree, shading_light(shot), size, 1)?)),
        (BLS, black_level.concat()),
        (GTM, longs(global_tone(&tones[15..81])?)),
        (ABF, noise(&raw_noise, &numbers(tree, "abf_anchors")?, shot.white_balance, size)),
        (PDPC, broken_pixels(&dots, shot.white_balance, exposures)),
        (GIC, green_balance(&find(tree.get("gic")?, &by_gain, mixed)?)),
        (HNR, colour_noise(tree, &by_contrast, size)?),
    ]);
    controls.extend(scale.map(|scale| (GIC_SCALE, words(scale.map(|v| scaled(v, 64.0, 1023))))));
    controls.extend(radius.map(|bytes| (GIC_RADIUS, bytes)));
    controls.push((BLOCKS, longs([blocks & !off])));
    Ok(controls)
}

fn words(values: impl IntoIterator<Item = i64>) -> Vec<u8> {
    values.into_iter().flat_map(|v| (v as u16).to_le_bytes()).collect()
}

fn longs(values: impl IntoIterator<Item = u32>) -> Vec<u8> {
    values.into_iter().flat_map(u32::to_le_bytes).collect()
}

/// A fraction as a whole number of steps, from 0 to `high`.
fn scaled(value: f64, steps: f64, high: i64) -> i64 {
    rounded(((value * steps) as f32).into(), high)
}

/// Numbers in a range where no calculation here overflows.
fn exact<const N: usize>(node: &Tree) -> Result<[f64; N]> {
    let values = node.numbers()?;
    require(values.iter().all(|v| v.abs() <= 65536.0), "a number in the tuning is too large")?;
    let count = values.len();
    values.try_into().map_err(|_| Refused(format!("the tuning has {count} values instead of {N}")))
}

fn numbers<const N: usize>(tree: &Tree, name: &str) -> Result<[f64; N]> {
    exact(tree.get(name)?)
}

/// A control that does not depend on the light.
fn fixed_bytes<const N: usize>(tree: &Tree, name: &str) -> Result<Vec<u8>> {
    Ok(numbers::<N>(tree, name)?.map(|v| v as u8).to_vec())
}

/// The values for this light: each of `triggers` chooses from one level of regions, and `mix`
/// makes the values between two of them.
fn find<const N: usize>(
    regions: &Tree,
    triggers: &[(&str, f64)],
    mix: impl Fn(&[f64; N], &[f64; N], f32) -> Result<[f64; N]> + Copy,
) -> Result<[f64; N]> {
    let Some(((key, value), inner)) = triggers.split_first() else {
        return exact(regions);
    };
    let pair = pair_of(regions, key, *value)?;
    let region = |i: usize| find(regions.item(i)?.get("v")?, inner, mix);
    let first = region(pair.a)?;
    if pair.a == pair.b {
        return Ok(first);
    }
    mix(&first, &region(pair.b)?, pair.ratio)
}

fn mixed<const N: usize>(a: &[f64; N], b: &[f64; N], ratio: f32) -> Result<[f64; N]> {
    exactly(blend(a, b, ratio)?, "regions of the tuning")
}

fn white_balance(shot: &Shot) -> Result<Vec<u8>> {
    let gains = shot.white_balance.map(|v| rounded((v as f32 * 1024.0).into(), 32767));
    require(!gains.contains(&0), "white balance")?;
    Ok(words(gains.into_iter().chain([0])))
}

/// Digital gain, more of it for colours whose curve starts higher.
fn stretch(digital_gain: f32, curves: &[f64; 4 * CURVE], reserve: &[f64; 4], black: u16) -> Result<Vec<u8>> {
    const LIMIT: f32 = 31.999;
    let gains: [f32; 4] = std::array::from_fn(|c| {
        let stretch = WHITE / (WHITE - curves[CURVE * c]);
        digital_gain * stretch as f32 * reserve[(c + 3) % 4] as f32
    });
    let highest = gains.into_iter().fold(0.0, f32::max);
    let limit = if highest > LIMIT { LIMIT / highest } else { 1.0 };
    let gains = gains.map(|gain| rounded((gain * limit * 1024.0).into(), 32768));
    require(gains.iter().all(|gain| (1..=32767).contains(gain)), "digital gain")?;
    Ok(words([i64::from(black.min(4095))].into_iter().chain(gains).chain([0])))
}

/// Makes the sensor's response straight: inputs, outputs and slopes of a curve for each colour.
fn linearize(curves: &[f64; 4 * CURVE]) -> Vec<u8> {
    let (mut knees, mut bases, mut slopes) = (vec![], vec![], vec![]);
    for curve in curves.chunks(CURVE) {
        let (knee, base) = curve.split_at(8);
        slopes.push(if knee[0] == 0.0 { 1.0 } else { (base[1] - base[0]) / knee[0] });
        for i in 1..8 {
            let width = knee[i] - knee[i - 1];
            slopes.push(if width == 0.0 { 0.0 } else { f64::from(((base[i + 1] - base[i]) / width) as f32) });
        }
        let last = ((WHITE - base[8]) / (WHITE - knee[7])) as f32;
        slopes.push(if knee[7] < WHITE { last.into() } else { 0.0 });
        knees.extend(knee.iter().map(|v| rounded(*v, 16383)));
        bases.extend(base.iter().map(|v| rounded(*v, 16383)));
    }
    words(knees.into_iter().chain(bases).chain(slopes.into_iter().map(|v| scaled(v, 4096.0, 16383))))
}

/// Tone curves for green, blue and red.
fn gamma(knots: &[f64; 3 * 65]) -> Vec<u8> {
    let curves = knots.chunks(65).flat_map(|curve| {
        let knot = |i: usize, high: i64| ((curve[i] + 0.5) as i64).min(high);
        let before = knot(63, 1023);
        let last = before + (knot(64, 1024) - before).clamp(-512, 511);
        (0..64).map(move |i| knot(i, 1023)).chain([last])
    });
    words(curves.chain([0]))
}

/// The hardware's points of the lens shading. Their distance is a multiple of a power of two,
/// so they reach beyond the picture and are not where the tuning has its points.
///
/// All distances are in pixels of one colour, half as many as the sensor has.
pub(super) struct Grid {
    size: [i64; 2],
    /// The distance of the points is `part << level`.
    pub part: [i64; 2],
    pub level: u32,
    /// How far the first point is outside of the picture.
    pub start: [i64; 2],
}

/// A picture that shows a part of the sensor, or all of it with fewer pixels.
struct View {
    /// Pixels of the sensor for each one of the picture.
    scale: i64,
    offset: [i64; 2],
    /// Distance of the tuning's points.
    cell: [f32; 2],
}

impl Grid {
    /// The gains of `mesh` for the hardware.
    pub fn shading(&self, tree: &Tree, light: ShadingLight, whole: [i64; 2], scale: i64) -> Result<Vec<i64>> {
        Ok(self.mesh(tree, light, whole, scale)?.into_iter().map(shading_gain).collect())
    }

    /// How much brighter each point has to be, because the lens darkens the edges. The gains are
    /// those of R, Gr, Gb and B. `whole` is the size of the picture that the tuning is for.
    pub fn mesh(&self, tree: &Tree, light: ShadingLight, whole: [i64; 2], scale: i64) -> Result<Vec<f32>> {
        let offset = [0, 1].map(|i| (whole[i] - self.size[i] * scale) / 2);
        require(scale > 0 && offset.iter().all(|v| *v >= 0), "the picture is larger than the lens shading")?;
        let [width, height] = whole.map(|v| (v / 2 - 1) as f32);
        let view = View { scale, offset, cell: [width * 0.0625, height / 12.0] };
        Ok(mesh(tree, light)?.iter().flat_map(|mesh| self.resample(mesh, &view)).collect())
    }

    /// These gains at the points of this grid.
    pub fn with(&self, gains: Vec<f32>) -> ShadingMesh {
        // The hardware counts pixels of one colour.
        let pixels = |lengths: [i64; 2]| lengths.map(|v| 2 * v as u32);
        ShadingMesh { cell: pixels(self.part), cells: 1 << self.level, outside: pixels(self.start), gains }
    }

    pub fn of(size: [i64; 2]) -> Result<Self> {
        const CELLS: [i64; 2] = [COLUMNS as i64 - 1, ROWS as i64 - 1];
        let half = size.map(|v| v / 2);
        let fitting = (0..4).rev().find_map(|level| {
            let scale = 1 << level;
            let part = [0, 1].map(|i| ((half[i] + CELLS[i] - 1) / CELLS[i] + scale - 1) / scale);
            let step = part.map(|v| v * scale);
            let excess = [0, 1].map(|i| step[i] * CELLS[i] - half[i]);
            let start = excess.map(|v| (v + 1) / 2);
            let fits = step[0] >= 18
                && step[1] >= 9
                && part.iter().all(|v| *v >= 9)
                && excess[0] < step[0]
                && excess[1] < step[1]
                && step[0] - start[0] >= 18
                && part[0] - start[0] % part[0] >= 9;
            fits.then_some(Self { size, part, level, start })
        });
        fitting.ok_or_else(|| Refused("lens shading for this size".into()))
    }

    /// The tuning's point before point `i` of the hardware, and the way to the next one.
    fn position(&self, view: &View, axis: usize, i: usize) -> (usize, f32) {
        let cell = view.cell[axis];
        let at = (i as i64 * (self.part[axis] << self.level) - self.start[axis]) * view.scale + view.offset[axis] / 2;
        let at = (cell + at as f32) / cell;
        (at.floor() as usize, at - at.floor())
    }

    fn resample(&self, mesh: &[f32], view: &View) -> Vec<f32> {
        const HIGHEST: f32 = 7.999;
        let mesh = extend(mesh);
        let mut gains = vec![];
        for row in 0..ROWS {
            let (y, down) = self.position(view, 1, row);
            for column in 0..COLUMNS {
                let (x, right) = self.position(view, 0, column);
                let edge = row == 0 || row == ROWS - 1 || column == 0 || column == COLUMNS - 1;
                let gain = if edge {
                    let line = |y: usize| right * mesh[y][x + 1] + (1.0 - right) * mesh[y][x];
                    down * line(y + 1) + (1.0 - down) * line(y)
                } else {
                    let line = |i: usize| {
                        let near = &mesh[y + i - 1];
                        cubic(right, [near[x - 1], near[x], near[x + 1], near[x + 2]]) * 10.0
                    };
                    cubic(down, [line(0), line(1), line(2), line(3)]) * 0.025
                };
                gains.push(gain.clamp(1.0, HIGHEST));
            }
        }
        gains
    }
}

pub(super) fn shading_gain(gain: f32) -> i64 {
    rounded((gain * 1024.0).into(), 8191).max(1024)
}

/// The gains of the lens shading at the tuning's points, for R, Gr, Gb and B.
fn mesh(tree: &Tree, (lux, cct, led): ShadingLight) -> Result<[Vec<f32>; 4]> {
    let mut mesh: [f64; 4 * MESH] = find(tree.get("lsc")?, &[("lux", lux), ("cct", cct)], mixed)?;
    if let Some(flash) = tree.member("lsc_flash") {
        mesh = mixed(&mesh, &numbers(flash, "v")?, lamp_ratio(flash, led)?)?;
    }
    // How this camera module differs from the one that the tuning was made with.
    if tree.member("lsc_module").is_some() {
        let module: [f64; 4 * MESH] = numbers(tree, "lsc_module")?;
        mesh.iter_mut().zip(module).for_each(|(gain, ratio)| *gain = (*gain as f32 * ratio as f32).into());
    }
    let mesh = mesh.map(|v| v as f32);
    let green: Vec<f32> =
        mesh[MESH..2 * MESH].iter().zip(&mesh[2 * MESH..3 * MESH]).map(|(r, b)| (b + r) * 0.5).collect();
    Ok([mesh[..MESH].to_vec(), green.clone(), green, mesh[3 * MESH..].to_vec()])
}

/// One more point on each side, as far from the edge's as the one inside.
fn extend(mesh: &[f32]) -> [[f32; COLUMNS + 2]; ROWS + 2] {
    let beyond = |edge: f32, inside: f32| edge + edge - inside;
    let mut wide = [[0.0; COLUMNS + 2]; ROWS + 2];
    for (wide, row) in wide[1..].iter_mut().zip(mesh.chunks(COLUMNS)) {
        wide[1..=COLUMNS].copy_from_slice(row);
        wide[0] = beyond(row[0], row[1]);
        wide[COLUMNS + 1] = beyond(row[COLUMNS - 1], row[COLUMNS - 2]);
    }
    for (outer, edge, inside) in [(0, 1, 2), (ROWS + 1, ROWS, ROWS - 1)] {
        for x in 1..=COLUMNS {
            wide[outer][x] = beyond(wide[edge][x], wide[inside][x]);
        }
        wide[outer][0] = beyond(wide[edge][1], wide[inside][2]);
        wide[outer][COLUMNS + 1] = beyond(wide[edge][COLUMNS], wide[inside][COLUMNS - 1]);
    }
    wide
}

/// Twice the value at `t` between the middle two of four points, on a smooth curve.
fn cubic(t: f32, points: [f32; 4]) -> f32 {
    let square = t * t;
    let cube = t * square;
    let three = cube * 3.0;
    let weights = [square + square - cube - t, three + square * -5.0 + 2.0, t + (square * 4.0 - three), cube - square];
    // The order matters for the last bit.
    weights[1] * points[1] + weights[0] * points[0] + weights[2] * points[2] + weights[3] * points[3]
}

/// The middle of the picture as the noise filters measure distance from it.
struct Middle {
    x: i64,
    y: i64,
    /// Squared distance of the first pixel.
    first: i64,
    /// The same in the filters' scale: a shift to the right, then a factor.
    shift: i64,
    factor: i64,
}

impl Middle {
    fn of([width, height]: [i64; 2]) -> Self {
        let (x, y) = (-(width / 2), -(height / 2));
        let first = x * x + y * y;
        let shift = (0..15).find(|s| first >> s <= 8191).unwrap_or(15);
        Self { x, y, first, shift, factor: (4095 * 64 / (first >> shift)).min(127) }
    }
}

/// `rise / gap` as a whole number and how far that is shifted to the left: as far as it stays
/// below `limit`.
fn slope(gap: i64, rise: i64, limit: i64) -> (i64, i64) {
    let log = |v: i64| (v as f64).ln();
    let size = rise.abs();
    let shift = match size {
        0 => 0,
        _ => (((log(gap) + log(limit) - log(size)) / 2f64.ln()) as i64).clamp(0, 15),
    };
    (((size << shift) / gap) * rise.signum(), shift)
}

/// Where the numbers of the raw noise filter are. Each name stands for the first of several.
const NOISE: usize = 6;
const CURVE_OFFSETS: usize = 71;
const DISTANCES: usize = 75;
const EDGE_SOFTNESS: usize = 93;
const STRENGTHS: usize = 97;
const KEPT_LEVELS: usize = 101;
const KEPT: usize = 106;
const RADIAL_EDGES: usize = 116;
const RADIAL_KEPT: usize = 121;
const ACTIVITY: usize = 126;
/// Two factors, two thresholds, two thresholds for smooth parts, and one for dark ones.
const ACTIVITY_LIMITS: usize = 158;
const DARK: usize = 165;
/// Threshold, least count, scale and strength.
const EDGES: usize = 207;
const EDGE_SCALES: usize = 211;

/// The noise filter for the sensor's raw pixels. It is stronger towards the corners, where
/// lens shading makes noise brighter.
fn noise(region: &[f64; 215], radii: &[f64; 5], white_balance: [f64; 3], size: [i64; 2]) -> Vec<u8> {
    let [max_shift, min_shift, offset, black, ..] = *region;
    let several = |from: usize, count: usize, steps: f64, high: i64| {
        region[from..from + count].iter().map(move |v| scaled(*v, steps, high))
    };
    let middle = Middle::of(size);

    // Over the distance from the middle, squared.
    let anchors = radii.map(|r| {
        let r = (r / radii[4]) as f32;
        (r * r * 4095.0) as i64
    });
    let edges: Vec<i64> = several(RADIAL_EDGES, 5, 256.0, 0xffff).collect();
    let kept: Vec<i64> = several(RADIAL_KEPT, 5, 256.0, 0xffff).collect();
    let gap = |i: usize| (anchors[i + 1] - anchors[i]).clamp(1, 4095);
    let edge_slopes: [_; 4] = std::array::from_fn(|i| slope(gap(i), (edges[i + 1] - edges[i]).clamp(0, 4095), 4095));
    let kept_slopes: [_; 4] = std::array::from_fn(|i| slope(gap(i), (kept[i + 1] - kept[i]).clamp(-256, 256), 255));

    // Over the brightness: how much of a small difference stays, for green and for the others.
    let mut levels: Vec<i64> = several(KEPT_LEVELS, 5, 4095.0, 4095).collect();
    (levels[0], levels[4]) = (0, 4095);
    let shares: Vec<i64> = several(KEPT, 10, 256.0, 256).collect();
    let share_slopes: Vec<_> = shares
        .chunks(5)
        .flat_map(|share| share.windows(2).zip(levels.windows(2)))
        .map(|(share, level)| slope((level[1] - level[0]).clamp(1, 4095), share[1] - share[0], 255))
        .collect();

    const DISTANCE_LIMITS: [(i64, i64); 3] = [(1, 4), (0, 2), (0, 1)];
    let distances = region[DISTANCES..DISTANCES + 18]
        .iter()
        .zip(DISTANCE_LIMITS.iter().cycle())
        .map(|(v, (low, high))| (*v as i64).clamp(*low, *high));
    let [r, g, b] = white_balance.map(|v| v as f32);
    let ratios = [(g, r), (r, g), (b, g), (g, b), (b, r), (r, b)];
    let limits = several(ACTIVITY_LIMITS, 7, 1.0, 8191).zip([8191, 8191, 8191, 4095, 255, 255, 4095]);
    let limits = limits.enumerate().map(|(i, (v, high))| v.min(high).max(i64::from(i == 2)));
    let grain: Vec<i64> = several(NOISE, 65, 4.0, 511).collect();
    // The hardware takes the last step without a sign.
    let last = grain[63] + if grain[64] < grain[63] { 511 } else { grain[64] - grain[63] };
    let whole = |v: f64, high: i64| rounded(v, high);

    let mut out = vec![];
    out.extend(several(EDGE_SOFTNESS, 4, 256.0, 4095));
    out.extend(distances);
    out.extend(several(CURVE_OFFSETS, 4, 1.0, 127));
    out.extend(several(STRENGTHS, 4, 256.0, 256));
    out.extend([whole(black, 4095), whole(max_shift, 15), whole(min_shift, 15), whole(offset, 4095)]);
    out.extend([middle.x, middle.y, middle.factor, middle.shift]);
    out.extend(anchors[..4].iter().map(|v| v.clamp(&0, &4095)));
    out.extend(edges[..4].iter().map(|v| v.clamp(&256, &4095)));
    out.extend(edge_slopes.map(|(slope, _)| slope.min(4095)));
    out.extend(edge_slopes.map(|(_, shift)| shift));
    out.extend(kept_slopes.map(|(_, shift)| shift));
    out.extend(kept[..4].iter().map(|v| v.min(&256)));
    out.extend(kept_slopes.map(|(slope, _)| slope.clamp(-512, 511)));
    out.extend(&levels[..4]);
    out.extend(shares.chunks(5).flat_map(|share| &share[..4]));
    out.extend(share_slopes.iter().map(|(slope, _)| slope.clamp(&-512, &511)));
    out.extend(share_slopes.iter().map(|(_, shift)| shift));
    out.extend(limits);
    out.extend(ratios.map(|(a, b)| rounded((a * 256.0 / b).into(), 4095)));
    out.extend([whole(region[EDGES + 1], 16), whole(region[EDGES], 15)]);
    out.extend([scaled(region[EDGES + 2], 64.0, 4095), scaled(region[EDGES + 3], 64.0, 64)]);
    out.extend(several(EDGE_SCALES, 4, 256.0, 4095));
    out.extend(&grain[..64]);
    out.push(last);
    out.extend(several(ACTIVITY, 32, 1.0, 511));
    out.extend(several(DARK, 42, 1.0, 256));
    [longs([middle.first as u32]), words(out)].concat()
}

/// Finds pixels that are far brighter or darker than their neighbours.
fn broken_pixels(region: &[f64; 12], [r, g, b]: [f64; 3], exposures: f64) -> Vec<u8> {
    let ratio = [rounded(exposures * 1024.0, 65535), rounded(256.0 / exposures, 65535)];
    let limits = [(0, 255), (1, 255), (4, 16383), (5, 16383), (6, 16383), (7, 16383), (8, 16383), (11, 16383)];
    let thresholds = limits.map(|(i, high)| rounded(region[i], high));
    let ratios = [r / g, b / g, g / r, g / b].map(|v| ((v * 4096.0 + 0.5).min(131_071.0) as u32).max(128));
    let switches = [region[10] as i64, region[9] as i64];
    [words(thresholds.into_iter().chain(switches).chain(ratio)), longs(ratios)].concat()
}

/// Evens out the two kinds of green pixels, and filters noise.
fn green_balance(region: &[f64; 69]) -> Vec<u8> {
    let (noise, rest) = region.split_at(65);
    let [scale, strength, offset, filter] = [rest[0], rest[1], rest[2], rest[3]];
    let first =
        [scaled(strength, 256.0, 256), scaled(scale, 64.0, 1023), rounded(offset, 16383), scaled(filter, 256.0, 256)];
    let noise = noise.iter().enumerate().map(|(i, v)| scaled(v.min(if i == 64 { 512.0 } else { 511.0 }), 4.0, 2048));
    words(first.into_iter().chain(noise).chain([0]))
}

/// The noise filter for brightness and colour, which spares skin and is stronger in the corners.
fn colour_noise(tree: &Tree, light: &[(&str, f64)], size: [i64; 2]) -> Result<Vec<u8>> {
    /// How much noise the filter leaves smooth: "high quality", as in every photo of the original.
    const SMOOTHING: u8 = 2;
    let registers = colour_noise_registers(
        &find(tree.get("hnr_par")?, light, mixed)?,
        &numbers(tree, "hnr_anchors")?,
        &Middle::of(size),
    )?;
    let mut out = longs(registers);

    let tables: [f64; 135] = find(tree.get("hnr_lut")?, light, mixed)?;
    let gains: [f64; 58] = find(tree.get("hnr_gain")?, light, mixed)?;
    let mut add = |values: &[f64], less: f64, high: i64| {
        out.extend(values.iter().map(|v| rounded(v - less, high) as u8));
    };
    add(&tables[..50], 0.0, 63);
    add(&tables[50..67], 0.0, 255);
    add(&tables[67..84], 0.0, 63);
    add(&tables[118..], 1.0, 31);
    add(&tables[84..101], 0.0, 255);
    add(&tables[101..118], 1.0, 31);
    add(&gains[..33], 0.0, 255);
    add(&gains[33..], 0.0, 63);
    out.extend([SMOOTHING, 0, 0]);
    Ok(out)
}

/// One register from numbers and the bit where each starts.
fn register<const N: usize>(fields: [(u32, u32); N]) -> u32 {
    fields.iter().fold(0, |all, (value, bit)| all | (value << bit))
}

fn colour_noise_registers(region: &[f64; 31], radii: &[f64; 7], middle: &Middle) -> Result<Vec<u32>> {
    let [luma_shift, low_u, low_v, gap_u, gap_v, adjust, scale, detail_shift, size_shift, ref rest @ ..] = *region;
    let [flat_percent, flat_offset, flat_strength, blend_adjust, ref rest @ ..] = *rest;
    let [hue_min, hue_max, y_min, y_max, ref rest @ ..] = *rest;
    // The least and the most colour of skin, where it is brightest and where it is darkest.
    let [bright_min, bright_max, dark_min, dark_max, probability, percent, skin_ratio, ref radial @ ..] = *rest;

    let whole = |v: f64, high: i64| rounded(v, high) as u32;
    let signed = |v: f64| v.round().clamp(-128.0, 127.0) as i8 as u8 as u32;
    let single = |v: f64| f64::from(v as f32);
    // Negative values wrap to the highest.
    let share = |v: f64| (single(v * 256.0).round() as i64 as u32).min(255);
    let hue = |v: f64, high: u32| (single(v * 256.0).abs().round() as u32).min(high);

    let (dark, bright) = (share(y_min), share(y_max));
    let height = f64::from(bright) - f64::from(dark);
    let skin_slope = |dark: f64, bright: f64| {
        if height > 0.0 {
            whole(single(single(single(dark - bright) / height) * 256.0), 255)
        } else {
            0
        }
    };
    let step = single(single(single(100.0 - percent) / single(200.0 * single(16.0 - probability))) * 256.0);

    let mut out = vec![
        register([(whole(gap_v, 7), 0), (signed(low_v), 4), (whole(gap_u, 7), 12), (signed(low_u), 16)]),
        register([(whole(scale, 15), 0), (whole(adjust, 63), 4)]),
        register([(hue(hue_max, 255), 0), (hue(hue_min, 1023), 8), (dark, 20)]),
        register([
            (bright, 0),
            (whole(step, 128), 8),
            (whole(single(skin_ratio * step), 128), 16),
            (whole(probability, 15).max(1), 24),
        ]),
        register([
            (skin_slope(dark_max, bright_max), 0),
            (skin_slope(dark_min, bright_min), 8),
            (share(bright_max), 16),
            (share(bright_min), 24),
        ]),
    ];

    let anchors = radii.map(|r| {
        let r = (r / radii[6]) as f32;
        (r * r * 1024.0).round() as i64
    });
    let gains: Vec<i64> = radial.iter().map(|v| ((v * 512.0) as f32).round() as i64).collect();
    let limited = |v: i64| v.clamp(0, 1023) as u32;
    out.extend((0..6).map(|i| register([(limited(gains[i]), 0), (limited(anchors[i]), 16)])));
    for (anchor, gain) in anchors.windows(2).zip(gains.windows(2)) {
        let gap = (anchor[1] - anchor[0]).clamp(0, 1023);
        require(gap != 0, "radii of the colour noise filter")?;
        let (slope, shift) = slope(gap, (gain[1] - gain[0]).clamp(-1023, 1023), 1023);
        out.push(register([(shift as u32, 0), (slope as u32 & 0x7ff, 16)]));
    }
    out.extend([
        register([(middle.y as u32 & 0x3fff, 0), (middle.x as u32 & 0x3fff, 16)]),
        middle.first as u32,
        register([(middle.shift as u32, 0), (middle.factor as u32, 8)]),
        register([(whole(flat_offset, 255), 0), (whole(flat_percent, 255), 8), (whole(flat_strength, 5), 16)]),
        register([
            (whole(blend_adjust, 63), 0),
            (whole(size_shift, 3), 8),
            (whole(detail_shift, 3), 12),
            (whole(luma_shift, 3), 16),
        ]),
    ]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{
        super::recorded::{check, each, stock},
        *,
    };

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_recordings() {
        check("bps", || {
            |tree, input| {
                let mut controls = bps(tree, &shot(input))?;
                // The fork has no ratio of exposures here, unlike the original.
                let pdpc = controls.iter_mut().find(|(id, _)| *id == PDPC).unwrap();
                pdpc.1[20..24].copy_from_slice(&words([1024, 256]));
                let words = |data: &[u8]| -> Vec<u32> {
                    data.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
                };
                Ok(controls
                    .iter()
                    .flat_map(|(id, data)| [vec![*id, data.len() as u32], words(data)].concat())
                    .collect())
            }
        });
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn matches_the_original() {
        stock("bps", || {
            |tree, input| {
                let (exposures, input) = input.split_last().unwrap();
                bps_of(tree, &shot(input), *exposures)
            }
        });
    }

    /// The original gives this mesh to the program that takes the tint out, which only scales the
    /// greens.
    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn flash_shading_matches_the_original() {
        each("stock-flash-shading", |camera, tree, cases| {
            for (input, expected) in cases {
                let [lux, cct, _, led] = input[..].try_into().unwrap();
                let tree = tree.get("bps").unwrap();
                let gains = Grid::of([4624, 3468]).unwrap().mesh(tree, (lux, cct, led), [4624, 3468], 1).unwrap();
                let (expected, greens) = (expected.unwrap(), MESH..3 * MESH);
                let expected = expected[greens.clone()].iter().map(|v| *v as f32);
                let factor = expected.clone().sum::<f32>() / 1024.0 / gains[greens.clone()].iter().sum::<f32>();
                let off = expected.zip(&gains[greens]).map(|(e, g)| (e - g * factor * 1024.0).abs());
                let off = off.fold(0.0, f32::max);
                println!("{camera} lamp x{led}: greens x{factor:.4}, at most {off:.2} of 1024 off");
                assert!(off < 1.5 && (factor - 1.0).abs() < 0.01);
            }
        });
    }

    fn shot(input: &[f64]) -> Shot {
        let [gain, lux, temperature_k, contrast, digital_gain, ref white_balance @ ..] = *input else {
            panic!("short input")
        };
        let white_balance = white_balance.try_into().unwrap();
        Shot { gain, lux, temperature_k, contrast, digital_gain, white_balance, matrix: None, tones: None, led: 0.0 }
    }

    #[test]
    fn even_shading_stays_even() {
        // The sizes of the A52's cameras, then others, as the size comes from a file.
        let known = [
            [4624, 3468],
            [4624, 2604],
            [3328, 1872],
            [2000, 1128],
            [4000, 3000],
            [4000, 2256],
            [3264, 2448],
            [3264, 1836],
            [2576, 1932],
        ];
        let others = (64..=8192).step_by(6).flat_map(|v| known.iter().flat_map(move |[w, h]| [[v, *h], [*w, v]]));
        for size in others {
            if let Ok(grid) = Grid::of(size) {
                let [width, height] = size.map(|v| (v / 2 - 1) as f32);
                let view = View { scale: 1, offset: [0, 0], cell: [width / 16.0, height / 12.0] };
                let gains = grid.resample(&[2.0; MESH], &view).into_iter().map(shading_gain);
                assert_eq!(gains.collect::<Vec<_>>(), [2048; MESH], "{size:?}");
            }
        }
        assert!(known.iter().all(|size| Grid::of(*size).is_ok()) && Grid::of([64, 64]).is_err());
    }
}
