//! How the original finds the tuning for a measured value and mixes neighbours.

use super::{Refused, Result, Tree};

pub fn require(ok: bool, what: &str) -> Result<()> {
    ok.then_some(()).ok_or_else(|| Refused(what.into()))
}

/// Two neighbouring regions and the share of the second one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pair {
    pub a: usize,
    pub b: usize,
    pub ratio: f32,
}

/// Each region is valid from the first to the second number of its interval. Between two
/// regions both count.
pub fn region_pair(regions: &[impl AsRef<[f64]>], trigger: f64) -> Result<Pair> {
    let value = trigger as f32;
    require(value.is_finite(), "a trigger is not a number")?;
    let edge = |region: usize, side: usize| {
        regions[region].as_ref().get(side).map(|v| *v as f32).ok_or_else(|| Refused("a region has no interval".into()))
    };
    for i in 0..regions.len() {
        let end = edge(i, 1)?;
        if value <= end || i == regions.len() - 1 {
            return Ok(Pair { a: i, b: i, ratio: 0.0 });
        }
        let start = edge(i + 1, 0)?;
        if value < start {
            let ratio = (f64::from(value) - f64::from(end)) / (f64::from(start) - f64::from(end));
            return Ok(Pair { a: i, b: i + 1, ratio: ratio as f32 });
        }
    }
    Err(Refused("the tuning has no regions".into()))
}

/// The same for rows that have their interval in the member `key`.
pub fn pair_of(rows: &Tree, key: &str, trigger: f64) -> Result<Pair> {
    let intervals: Vec<_> = rows.items().iter().map(|row| row.get(key)?.numbers()).collect::<Result<_>>()?;
    region_pair(&intervals, trigger)
}

/// Mixes whole and fractional parts separately, as the original does.
pub fn blend(a: &[f64], b: &[f64], ratio: f32) -> Result<Vec<f64>> {
    if ratio == 0.0 {
        return Ok(a.to_vec());
    }
    if ratio == 1.0 {
        return Ok(b.to_vec());
    }
    require(a.len() == b.len(), "two regions have different sizes")?;
    let mixed = a.iter().zip(b).map(|(a, b)| {
        let (x, y) = (*a as f32, *b as f32);
        let (whole_x, whole_y) = (x.trunc(), y.trunc());
        let (part_x, part_y) = (f64::from(x - whole_x), f64::from(y - whole_y));
        let scaled = part_x * 1_000_000.0;
        let part = f64::from((scaled + (part_y * 1_000_000.0 - scaled) * f64::from(ratio)) as f32) / 1_000_000.0;
        let whole = f64::from(whole_x) + f64::from(whole_y - whole_x) * f64::from(ratio);
        f64::from(part as f32 + whole as f32)
    });
    Ok(mixed.collect())
}

/// The values `v` of `rows`, mixed for one trigger.
pub fn blend_rows(rows: &Tree, key: &str, trigger: f64) -> Result<Vec<f64>> {
    let pair = pair_of(rows, key, trigger)?;
    let values = |row: usize| rows.item(row)?.get("v")?.numbers();
    blend(&values(pair.a)?, &values(pair.b)?, pair.ratio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_meet_in_between() {
        let regions = [[1.0, 2.0], [4.0, 8.0]];
        let at = |v| region_pair(&regions, v).map(|p| (p.a, p.b, p.ratio));
        assert_eq!(at(0.5), Ok((0, 0, 0.0)));
        assert_eq!(at(2.0), Ok((0, 0, 0.0)));
        assert_eq!(at(3.0), Ok((0, 1, 0.5)));
        assert_eq!(at(4.0), Ok((1, 1, 0.0)));
        assert_eq!(at(99.0), Ok((1, 1, 0.0)));
        assert!(at(f64::NAN).is_err() && region_pair(&[[0.0; 2]; 0], 1.0).is_err());
        assert_eq!(blend(&[1.0, -2.5], &[2.0, 3.5], 0.5), Ok(vec![1.5, 0.5]));
        assert!(blend(&[1.0], &[], 0.5).is_err());
    }
}
