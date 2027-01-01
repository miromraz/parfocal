//! Tables inside stock's libraries. They are found by their form, so that other versions of a library work too.

use super::{chromatix::*, live::MESH};

const POINTS: usize = 33;

/// Where Samsung's lens correction reads the 33 x 33 points of a picture of 4032 x 3024: all columns, then all rows.
pub fn lens(library: &[u8]) -> Result<Value> {
    const TABLE: usize = POINTS * POINTS * 4;
    const CENTRE: usize = TABLE / 8 * 4;
    let fits = |at: &usize| {
        let value = |i| f32_at(library, at + i);
        value(CENTRE) == Ok(2016.0) && value(TABLE + CENTRE) == Ok(1512.0)
    };
    for at in (0..library.len().saturating_sub(2 * TABLE - 1)).step_by(4).filter(fits) {
        let Ok(points) = Record(library).floats(at, 2 * POINTS * POINTS) else { continue };
        let (columns, rows) = points.split_at(POINTS * POINTS);
        let rising = (0..POINTS * POINTS)
            .all(|i| (i % POINTS == 0 || columns[i - 1] < columns[i]) && (i < POINTS || rows[i - POINTS] < rows[i]));
        if rising {
            return Ok(points.into());
        }
    }
    Err("there is no table for the lens in it".into())
}

/// The rule by which stock chooses the kind of a photo, for the camera called `name` in its library for exposure.
/// `pictures` has the flags of HDR photos with the brightness of their pictures in stops, None for a merged one.
pub fn choice(library: &[u8], name: &str, night: bool, pictures: &[(u16, &[Option<i8>])]) -> Result<Value> {
    const TABLE: usize = 0x1788;
    let key = [name.as_bytes(), b"\0"].concat();
    let fits = |at: &usize| library[*at..].starts_with(&key) && u32_at(library, at + 0x1028) == Ok(1);
    let at = (0..library.len().saturating_sub(TABLE - 1)).find(fits);
    let table = &library[at.ok_or_else(|| format!("there is no table for {name} in it"))?..][..TABLE];
    let u = |at| u32_at(table, at);
    let f = |at| f32_at(table, at);
    let u16_at = |at| bytes(table, at).map(u16::from_le_bytes);
    let row = |axis: u32, at: usize, zoom: [u32; 2], flag: u16| -> Result<Value> {
        Ok(Value::List(vec![
            axis.into(),
            f(at)?.into(),
            f(at + 4)?.into(),
            zoom[0].into(),
            zoom[1].into(),
            u32::from(flag).into(),
        ]))
    };
    const ALL: [u32; 2] = [0, 1 << 20];

    let (on, axis) = (u(0x1028)? != 0, u(0x102c)?);
    let (mut frames, mut zooms) = (vec![], vec![]);
    for z in 0..5 {
        let start = 0x1030 + 0x54 * z;
        let zoom: [u32; 2] = [u16_at(start)?.into(), u16_at(start + 2)?.into()];
        // The original takes the first range of the zoom only.
        if zooms.iter().any(|[a, b]: &[u32; 2]| zoom[0].max(*a) < zoom[1].min(*b)) {
            return Err("its ranges of the zoom overlap".into());
        }
        zooms.push(zoom);
        for r in 0..4 {
            let at = start + 4 + 0x14 * r;
            if on && zoom[0] < zoom[1] && f(at)? < f(at + 4)? {
                frames.push(row(axis, at, zoom, u16_at(at + 8)?)?);
            }
        }
    }

    let (on, always, axis) = (u(0x1468)? != 0, u(0x146c)?, u(0x1470)?);
    let (mut hdr, mut merged) = (vec![], std::collections::BTreeMap::new());
    for r in 0..4 {
        let at = 0x1494 + 12 * r;
        if f(at)? < f(at + 4)? {
            let (flag, count) = (u16_at(at + 8)?, table[at + 10]);
            if merged.insert(flag, count).is_some_and(|c| c != count) {
                return Err("its HDR photos differ in the number of frames".into());
            }
            if on {
                hdr.push(row(axis, at, ALL, flag)?);
            }
        }
    }
    let mut groups = vec![];
    for (flag, count) in merged {
        if let Some((_, stops)) = pictures.iter().find(|(f, _)| *f == flag) {
            let group = list(*stops, |s| {
                Ok(match s {
                    Some(stops) => vec![i64::from(*stops), 1],
                    None => vec![0, i64::from(count)],
                }
                .into())
            })?;
            groups.push(Value::List(vec![u32::from(flag).into(), group]));
        }
    }

    let (on, axis) = (u(0x14c4)? != 0, u(0x14c8)?);
    let mut dark = vec![];
    for at in [0x14dc, 0x14e8] {
        if night && on && f(at)? < f(at + 4)? {
            dark.push(row(axis, at, ALL, u16_at(at + 8)?)?);
        }
    }
    let s = (0..14).map(|i| f(0x13d0 + 4 * i)).collect::<Result<Vec<_>>>()?;
    let mut limits: Vec<Value> = (2..5).map(|i| [s[i], s[i + 3], s[i + 6], s[i + 9]].into()).collect();
    limits.push([1e9f64, s[0].into(), s[1].into(), s[1].into()].into());
    Ok(map([
        ("frames", frames.into()),
        ("hdr", hdr.into()),
        ("always_hdr", u32::from(always == 1).into()),
        ("night", dark.into()),
        ("limits", limits.into()),
        ("pictures", groups.into()),
    ]))
}

/// Where a camera module keeps its lens shading and name, and the parts with a checksum behind them: start and length.
pub struct Layout {
    pub place: super::memory::Place,
    pub shading: usize,
    pub name: usize,
    pub parts: &'static [(usize, usize)],
}

const COLUMNS: usize = 17;
const ROWS: usize = 13;

/// How much light this module lets through at 17 x 13 points, for red, two greens and blue, 4095 for all of it.
/// A port of SECtoQC_LSC: the module has a coarse grid, and `library`, stock's libsec2qc_conversion.so,
/// the measured grids of its kind of module.
pub fn module_shading(memory: &[u8], layout: &Layout, library: &[u8]) -> Result<Vec<u16>> {
    if !layout.parts.iter().all(|part| intact(memory, *part)) {
        return Err("the memory of the module has a wrong checksum".into());
    }
    let kind = memory.get(layout.name..layout.name + 5).ok_or("the memory of the module is too short")?;
    let (master, rest) = master(library, kind)?;

    let at = layout.shading;
    let head: [u8; 2] = bytes(memory, at)?;
    let m = usize::from(head[0] % 10);
    if head[0] > 109 || m > 6 || head[1] == 0 || head[1] == 255 {
        return Err("the module has no lens shading in its memory".into());
    }
    let (columns, rows) = (2 * m + 5, 2 * m + 3);
    let n = columns * rows;
    let mut out = vec![];
    for c in 0..4 {
        let start = at + 1 + c * (n - 1);
        let stored = memory.get(start..start + n - 1).ok_or("the memory of the module is too short")?;
        let mut own: Vec<f64> = stored.iter().map(|v| f64::from(*v) / 256.0).collect();
        own.insert(n / 2, 1.0); // The centre is not stored.
        let left_over = |i: usize, size: usize| bytes(rest, 8 * (size * c + i)).map(f64::from_le_bytes);
        let plane: Vec<f64> = if m == 6 {
            let fine = resample(columns, rows, &own, &steps(16.0, COLUMNS), &steps(14.0, ROWS));
            fine.iter().enumerate().map(|(i, v)| Ok(v - left_over(i, MESH)?)).collect::<Result<_>>()?
        } else {
            let typical: Vec<f64> = master[MESH * c..][..MESH].iter().map(|v| f64::from(*v) / 4095.0).collect();
            let coarse = resample(COLUMNS, ROWS, &typical, &steps(16.0, columns), &steps(12.0, rows));
            let ratio: Vec<f64> = (0..n).map(|i| Ok((own[i] - left_over(i, n)?) / coarse[i])).collect::<Result<_>>()?;
            let (x, y) = (steps((columns - 1) as f64, COLUMNS), steps((rows - 1) as f64, ROWS));
            let fine = resample(columns, rows, &ratio, &x, &y);
            fine.iter().zip(&typical).map(|(a, b)| a * b).collect()
        };
        for v in plane {
            let v = v * 4095.0;
            if !(0.0..65536.0).contains(&v) {
                return Err("the lens shading of the module is damaged".into());
            }
            out.push(v as u16);
        }
    }
    Ok(out)
}

pub fn intact(memory: &[u8], (start, length): (usize, usize)) -> bool {
    memory.get(start..start + length).is_some_and(|part| Ok(crc32(part)) == u32_at(memory, start + length))
}

/// The grid of a kind of module, and the numbers behind it. The library has the names of all kinds in
/// fields of 6 bytes, then their grids in the same order. The centre of a grid has the largest value.
fn master<'a>(library: &'a [u8], kind: &[u8]) -> Result<(Vec<u16>, &'a [u8])> {
    let unknown = || format!("stock has no lens shading for the module {}", String::from_utf8_lossy(kind));
    let name =
        |at: usize| library.get(at..at + 6).is_some_and(|n| n[..5].iter().all(u8::is_ascii_alphanumeric) && n[5] == 0);
    let key = [kind, b"\0"].concat();
    let mut start = library.windows(6).position(|w| w == key).filter(|at| name(*at)).ok_or_else(unknown)?;
    let mut before = 0;
    while start >= 6 && name(start - 6) {
        start -= 6;
        before += 1;
    }
    let size = 4 * MESH * 2;
    for at in start..library.len().saturating_sub(size - 1) {
        let value = |i: usize| u16::from_le_bytes([library[at + 2 * i], library[at + 2 * i + 1]]);
        if (0..4).all(|c| value(MESH * c + MESH / 2) == 4095) && (0..4 * MESH).all(|i| (1..=4095).contains(&value(i))) {
            if before == 0 {
                let rest = &library[(at + size + 1).next_multiple_of(8).min(library.len())..];
                return Ok(((0..4 * MESH).map(value).collect(), rest));
            }
            before -= 1;
        }
    }
    Err(unknown())
}

fn steps(last: f64, count: usize) -> Vec<f64> {
    (0..count).map(|i| last / (count - 1) as f64 * i as f64).collect()
}

/// BiquadraticResampling: a curve through three points beside the wanted place, for both directions.
fn resample(columns: usize, rows: usize, source: &[f64], xs: &[f64], ys: &[f64]) -> Vec<f64> {
    fn along(values: &[f64], x: f64) -> f64 {
        let (count, whole) = (values.len(), x as usize);
        let middle = (count - 1) as f64 * 0.5;
        let i = if whole == 0 {
            0
        } else if whole == count - 1 {
            count - 3
        } else if (middle - 1.0..=middle + 1.0).contains(&x) {
            middle as usize - 1
        } else {
            whole - 1
        };
        let [x0, x1, x2] = [i as f64, (i + 1) as f64, (i + 2) as f64];
        let (y0, y1, y2) = (values[i], values[i + 1], values[i + 2]);
        let a = (y1 - y0) / (x1 - x0);
        let b = ((y2 - y1) / (x2 - x1) - a) / (x2 - x0);
        y0 + (x - x0) * a + (x - x1) * ((x - x0) * b)
    }
    let lines: Vec<Vec<f64>> =
        (0..rows).map(|y| xs.iter().map(|x| along(&source[columns * y..][..columns], *x)).collect()).collect();
    let column = |i: usize| lines.iter().map(|l| l[i]).collect::<Vec<_>>();
    ys.iter().flat_map(|y| (0..xs.len()).map(|i| along(&column(i), *y)).collect::<Vec<_>>()).collect()
}

pub fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |c, _| if c & 1 == 1 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 })
    })
}
