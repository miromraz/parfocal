//! Finds how the camera moved since the last frame, so that the noise filter can lay the last
//! picture over the new one, and writes that movement as the table of the warp unit.

use super::maths::require;
use super::{Picture, Result};
use std::ops::{Add, Div, Mul, Sub};

pub(super) const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

/// How far off a block may be, in squared pixels of the reduced picture.
const TOLERANCE: f32 = 0.4;
/// The random search ends when the chance that it missed the movement is below this.
const MISSED: f64 = 1e-4;
/// Enough tries for that when half of the blocks follow the camera.
const TRIES: u32 = 143;

/// The movement of one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Moved {
    /// How much the noise filter may trust the movement, 100 to 256.
    pub confidence: u32,
    /// From places in the new picture to places in the last one, row by row.
    pub transform: [f64; 9],
}

/// The motion of one stream, frame by frame.
#[derive(Debug, Default)]
pub struct Motion {
    /// The last movement was not used. The next one has to be clearer then.
    distrusted: bool,
}

impl Motion {
    /// `vectors` is what the motion search wrote, nothing for the first frame. Frames count
    /// from 1. `picture` is the size of the full picture.
    pub fn step(&mut self, vectors: Option<&[u8]>, frame: u32, picture: (u32, u32)) -> Result<Moved> {
        let search = Search::of(picture);
        let mut moved = (0, IDENTITY);
        if let Some(vectors) = vectors {
            let blocks = search.blocks(vectors)?;
            if frame != 1 {
                if let Some((movement, followers)) = find_movement(&blocks)? {
                    moved = (search.confidence(&movement, &followers), search.full_size(&movement));
                }
            }
        }
        let (confidence, transform) = moved;
        self.distrusted = confidence < if self.distrusted { 158 } else { 128 };
        Ok(Moved {
            confidence: confidence.clamp(100, 256),
            transform: if self.distrusted { IDENTITY } else { transform },
        })
    }
}

/// A quarter of a size in each direction, in whole squares of 2x2 pixels.
pub const fn smaller((width, height): (u32, u32)) -> (u32, u32) {
    (width.div_ceil(4).next_multiple_of(2), height.div_ceil(4).next_multiple_of(2))
}

/// The reduced picture in which the hardware looks for motion.
struct Search {
    width: usize,
    height: usize,
    /// How much smaller than the full picture.
    scale: f32,
    /// Of the full picture.
    middle: [f32; 2],
}

/// The middle of a block in the new picture (`x`, `y`) and in the last one (`u`, `v`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Block {
    x: f32,
    y: f32,
    u: f32,
    v: f32,
}

impl Search {
    /// The Galaxy A52's preview is searched in a quarter of its size, and all others in a
    /// sixteenth.
    fn of(picture: (u32, u32)) -> Self {
        let quarter = smaller(picture);
        let (size, scale) = if picture == (1440, 1080) { (quarter, 4.0) } else { (smaller(quarter), 16.0) };
        let middle = [picture.0, picture.1].map(|length| length as f32 * 0.5);
        Self { width: size.0 as usize, height: size.1 as usize, scale, middle }
    }

    /// The hardware writes three `i16` for each block of 12x8: the motion in 1/16 pixels and
    /// how much texture there is. Blocks without texture are left out.
    fn blocks(&self, vectors: &[u8]) -> Result<Vec<Block>> {
        let columns = self.width.div_ceil(12);
        require(vectors.len() == 6 * columns * self.height.div_ceil(8), "the motion vectors have a wrong size")?;
        let blocks = vectors.chunks_exact(6).enumerate().filter_map(|(i, vector)| {
            let [dx, dy, texture] = [0, 2, 4].map(|at| i16::from_le_bytes([vector[at], vector[at + 1]]));
            let x = (12 * (i % columns) + 6) as f32;
            // The last row is moved up to end with the picture.
            let y = ((8 * (i / columns)).min(self.height - 8) + 4) as f32;
            (texture > 1).then(|| Block { x, y, u: x + f32::from(dx) * 0.0625, v: y + f32::from(dy) * 0.0625 })
        });
        Ok(blocks.collect())
    }

    /// 0 to 256: high when the blocks that follow the movement are many and spread over the
    /// picture. A strong movement needs more of them.
    fn confidence(&self, movement: &Similarity<f32>, followers: &[Block]) -> u32 {
        let mut grid = [[false; 16]; 16];
        for block in followers {
            // The middle of a block that ends behind the picture can be there, too.
            let column = (block.x as usize * 16 / self.width).min(15);
            grid[block.y as usize * 16 / self.height][column] = true;
        }

        let (wide, high) = (self.width as f32 / 1920.0, self.height as f32 / 1080.0);
        let across = wide * -movement.b / high;
        let down = high * movement.b / wide;
        let strength = ((down + across).abs() * 1000.0).max(across.abs() * 500.0).max((movement.a - 1.0).abs() * 500.0);

        let needed = (strength as i32).saturating_mul(2).min(60) + 25;
        let cells = grid.as_flattened().iter().filter(|used| **used).count() as i32;
        let by_number = ((cells * 256 - 1280).max(0) + needed / 2) / needed;
        let score = coverage(&grid, if strength > 10.0 { 1 } else { 2 });
        let by_coverage = if score < 499 { 256 * score.div_ceil(2) / 250 } else { 256 };
        by_coverage.min(by_number as u32)
    }

    /// The movement for the full picture, with its middle as the origin.
    fn full_size(&self, movement: &Similarity<f32>) -> [f64; 9] {
        // The original never gives a negative zero.
        let (a, b, minus_b) = (movement.a + 0.0, movement.b + 0.0, 0.0 - movement.b);
        let [middle_x, middle_y] = self.middle;
        let x = movement.x * self.scale + (middle_y * b + middle_x * a - middle_x);
        let y = movement.y * self.scale + (middle_x * minus_b + middle_y * a - middle_y);
        [a, b, x, minus_b, a, y, 0.0, 0.0, 1.0].map(f64::from)
    }
}

/// Two points for each cell that has a used one within `radius`, one for others at the edge.
fn coverage(grid: &[[bool; 16]; 16], radius: usize) -> u32 {
    let near = |at: usize| at.saturating_sub(radius)..=(at + radius).min(15);
    let mut score = 0;
    for y in 0..16 {
        for x in 0..16 {
            if grid[near(y)].iter().any(|row| row[near(x)].contains(&true)) {
                score += 2;
            } else if [x, y].iter().any(|at| [0, 15].contains(at)) {
                score += 1;
            }
        }
    }
    score
}

/// A turn with zoom, then a shift: `u = a x + b y + x0` and `v = a y - b x + y0`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Similarity<T> {
    a: T,
    b: T,
    x: T,
    y: T,
}

/// Least squares over all `blocks`, by elimination in the order of the original.
///
/// The original looks for pivots near zero and checks its reciprocals. Neither can fail: the
/// blocks are at least 6 pixels apart, within a small picture.
fn fit<T>(blocks: &[Block]) -> Similarity<T>
where
    T: Copy + From<f32> + Add<Output = T> + Sub<Output = T> + Mul<Output = T> + Div<Output = T>,
{
    let sum = |term: fn(T, T, T, T) -> T| {
        let terms = blocks.iter().map(|b| term(b.x.into(), b.y.into(), b.u.into(), b.v.into()));
        terms.fold(T::from(0.0), T::add)
    };
    let one = T::from(1.0);
    let count = T::from(blocks.len() as f32);
    let (x, y) = (sum(|x, _, _, _| x), sum(|_, y, _, _| y));
    let squares = sum(|x, _, _, _| x * x) + sum(|_, y, _, _| y * y);
    let along = sum(|x, _, u, _| u * x) + sum(|_, y, _, v| v * y);
    let across = sum(|_, y, u, _| u * y) - sum(|x, _, _, v| v * x);

    let scale = one / squares;
    let (mean_x, mean_y) = (scale * x, scale * y);
    let pivot_x = one / (count - x * mean_x - y * mean_y);
    let mixed = x * mean_y - y * mean_x;
    let share = pivot_x * (y * mean_x - x * mean_y);
    let pivot_y = one / (count - y * mean_y - x * mean_x - mixed * share);

    let (a, b) = (scale * along, scale * across);
    let shift_x = pivot_x * (sum(|_, _, u, _| u) - x * a - y * b);
    let shift_y = pivot_y * (sum(|_, _, _, v| v) - y * a + x * b - mixed * shift_x);
    let shift_x = shift_x - share * shift_y;
    Similarity {
        a: a - mean_y * shift_y - mean_x * shift_x,
        b: b + mean_x * shift_y - mean_y * shift_x,
        x: shift_x,
        y: shift_y,
    }
}

/// The movement that most blocks follow, and these blocks. Other blocks can show things that
/// move by themselves, or be wrong. It tries four random blocks at a time (RANSAC).
fn find_movement(blocks: &[Block]) -> Result<Option<(Similarity<f32>, Vec<Block>)>> {
    let count = blocks.len();
    if count < 4 {
        return Ok(None);
    }
    let mut shuffled = blocks.to_vec();
    let (mut random, mut carry) = (u32::MAX, 0);
    let (mut best, mut best_cost, mut most) = (None, f32::MAX, 0);
    let mut tries = if count == 4 { 1 } else { TRIES };
    let mut tried = 0;
    loop {
        for i in 0..4 {
            let next = u64::from(random) * 0xf83f_630a + carry;
            (random, carry) = (next as u32, next >> 32);
            shuffled.swap(i, i + random as usize % (count - i));
        }
        let (four, others) = shuffled.split_at(4);
        let movement = fit::<f32>(four);
        let usable = |v: f32| v == 0.0 || v.is_normal();
        require(
            [movement.a, movement.b, movement.x, movement.y].into_iter().all(usable),
            "the motion vectors give no movement",
        )?;

        let (mut followers, cost) = followers(four, &movement);
        if followers.len() == 4 {
            let (more, more_cost) = self::followers(others, &movement);
            followers.extend(more);
            if followers.len() > most {
                most = followers.len();
                tries = tries_for(most, count);
            }
            if cost + more_cost < best_cost {
                best_cost = cost + more_cost;
                best = Some(followers);
            }
        }
        tried += 1;
        if tried >= tries {
            break;
        }
    }
    Ok(best.map(|followers| {
        let Similarity { a, b, x, y } = fit::<f64>(&followers);
        (Similarity { a: a as f32, b: b as f32, x: x as f32, y: y as f32 }, followers)
    }))
}

/// How many tries find four good blocks when `good` of `all` are.
fn tries_for(good: usize, all: usize) -> u32 {
    let share = (good as f64 / all as f64).max(0.5);
    (MISSED.ln() / (1.0 - share.powf(4.0)).ln()).ceil() as u32
}

/// The blocks that follow `movement`, and the squared error of all, limited for the others.
fn followers(blocks: &[Block], movement: &Similarity<f32>) -> (Vec<Block>, f32) {
    let Similarity { a, b, x, y } = *movement;
    // The original takes four blocks at a time with vector instructions, which round very
    // small numbers to zero, and adds in another order for the rest.
    let in_fours = blocks.len() / 4 * 4;
    let mut cost = 0.0;
    let mut following = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        let error = if i < in_fours {
            let dx = flush(flush(flush(x + a * block.x) + b * block.y) - block.u);
            let dy = flush(flush(flush(y + -b * block.x) + a * block.y) - block.v);
            flush(flush(dx * dx) + flush(dy * dy))
        } else {
            let dx = x + (b * block.y + a * block.x) - block.u;
            let dy = y + (a * block.y + -b * block.x) - block.v;
            dx * dx + dy * dy
        };
        if error < TOLERANCE {
            following.push(*block);
            cost += error;
        } else {
            cost += TOLERANCE;
        }
    }
    (following, cost)
}

fn flush(v: f32) -> f32 {
    if v.is_subnormal() {
        0.0
    } else {
        v
    }
}

/// The table of the warp unit (ICA) for a transform. Only the first 8 words are used, one for
/// each coefficient: a mantissa of 16 bits and an exponent of 6.
pub fn ica2_lut(transform: &[f64; 9], picture: Picture) -> Result<[u32; 72]> {
    let t = transform.map(|v| v as f32);
    require(t.iter().all(|v| v.is_finite()), "the transform is not finite")?;

    // The unit calculates as if each picture had 8192x6144 pixels.
    let (up_x, up_y) = (8192.0 / f64::from(picture.width), 6144.0 / f64::from(picture.height));
    let (down_x, down_y) = (1.0 / up_x, 1.0 / up_y);
    let t = t.map(f64::from);
    let coefficients = [
        t[0],
        up_x * (down_y * t[1]),
        up_x * t[2],
        up_y * (down_x * t[3]),
        t[4],
        up_y * t[5],
        down_x * t[6],
        down_y * t[7],
    ];

    let mut words = [0; 72];
    let divisor = t[8] as f32;
    if divisor != 0.0 {
        for (word, coefficient) in words.iter_mut().zip(coefficients) {
            *word = mantissa_and_exponent(coefficient as f32 / divisor)?;
        }
    }
    Ok(words)
}

/// `mantissa * 2^(exponent - 15)`
fn mantissa_and_exponent(v: f32) -> Result<u32> {
    const LIMIT: i32 = 1 << 15;
    require(v.is_finite(), "a coefficient of the transform is not finite")?;
    if v == 0.0 {
        return Ok(0);
    }
    let v = f64::from(v);
    let log = v.abs().ln() as f32;
    let mut exponent = (f64::from(log) / std::f64::consts::LN_2 + 1.0).floor() as i32;
    let mut mantissa = (0.5 + 2f64.powi(15 - exponent) * v).floor() as i32;
    if mantissa.abs() == LIMIT {
        mantissa /= 2;
        exponent += 1;
    }
    if exponent >= 32 {
        exponent = 31;
        mantissa = (LIMIT - 1) * mantissa.signum();
    }
    Ok(if exponent <= -33 { 0 } else { ((exponent as u32 & 0x3f) << 16) | (mantissa as u32 & 0xffff) })
}

#[cfg(test)]
mod tests {
    use super::super::recorded;
    use super::*;

    const PREVIEW: (u32, u32) = (1440, 1080);
    const FHD: (u32, u32) = (1920, 1088);

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn motion_as_recorded() {
        recorded::check("motion", || {
            let (mut motion, mut stream) = (Motion::default(), None);
            move |_, input| {
                if stream.replace(input[0]) != Some(input[0]) {
                    motion = Motion::default();
                }
                let vectors: Vec<u8> = input[2..].iter().flat_map(|v| (*v as i16).to_le_bytes()).collect();
                let vectors = (!vectors.is_empty()).then_some(&vectors[..]);
                let moved = motion.step(vectors, input[1] as u32, if input[0] != 0.0 { FHD } else { PREVIEW })?;
                let words = moved.transform.iter().map(|v| v.to_bits()).flat_map(|v| [v as u32, (v >> 32) as u32]);
                Ok([moved.confidence].into_iter().chain(words).collect())
            }
        });
    }

    #[test]
    #[ignore = "needs recordings, see the module stock"]
    fn warp_as_recorded() {
        recorded::check("ica", || {
            |_, input| {
                let transform = input[..9].try_into().unwrap();
                ica2_lut(transform, recorded::picture(&input[9..])).map(|words| words.to_vec())
            }
        });
    }

    /// Every block moved by (`dx`, `dy`) sixteenths.
    fn shifted(dx: i16, dy: i16) -> Vec<u8> {
        [dx, dy, 30].map(i16::to_le_bytes).as_flattened().repeat(30 * 34)
    }

    #[test]
    fn follows_a_shift() {
        let mut motion = Motion::default();
        assert_eq!(motion.step(None, 1, PREVIEW), Ok(Moved { confidence: 100, transform: IDENTITY }));
        let moved = motion.step(Some(&shifted(32, -16)), 2, PREVIEW).unwrap();
        assert_eq!(moved.confidence, 256);
        for (got, expected) in moved.transform.iter().zip([1.0, 0.0, 8.0, 0.0, 1.0, -4.0, 0.0, 0.0, 1.0]) {
            assert!((got - expected).abs() < 0.01, "{:?}", moved.transform);
        }
        // 126 columns, which end in the middle of the last block of 12.
        let whole =
            motion.step(Some(&[32, 0, 30].map(i16::to_le_bytes).as_flattened().repeat(11 * 9)), 3, (2016, 1136));
        assert_eq!(whole.unwrap().confidence, 256);
        assert!(motion.step(Some(&[0; 540]), 3, PREVIEW).is_err());
        assert!(motion.step(Some(&[0; 540]), 3, FHD).is_ok());
    }

    #[test]
    fn packs_coefficients() {
        let picture = Picture { width: 8192, height: 6144, passes: 3 };
        let words = ica2_lut(&[1.0, -0.5, 1e12, 0.0, 1e-12, -1e12, 0.0, 0.0, 1.0], picture).unwrap();
        assert_eq!(words[..6], [0x1_4000, 0xc000, 0x1f_7fff, 0, 0, 0x1f_8001]);
        assert!(ica2_lut(&[f64::NAN; 9], picture).is_err());
    }
}
