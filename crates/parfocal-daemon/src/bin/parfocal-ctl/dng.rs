//! Writes one raw frame as an uncompressed 16-bit DNG.

use parfocal_v4l2::RawFormat;
use std::io::{self, Write};

pub struct Raw<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub layout: RawFormat,
    /// For the R, Gr, Gb and B pixels in sensor codes, if known.
    pub black: Option<[u16; 4]>,
    pub model: &'a str,
}

const BYTE: u16 = 1;
const ASCII: u16 = 2;
const SHORT: u16 = 3;
const LONG: u16 = 4;
const RATIONAL: u16 = 5;

/// `raw.data` has to hold `height` lines of `stride` bytes.
pub fn write(out: &mut impl Write, raw: &Raw) -> io::Result<()> {
    let short = |v: u16| v.to_le_bytes().to_vec();
    let long = |v: u32| v.to_le_bytes().to_vec();
    let mut model = raw.model.as_bytes().to_vec();
    model.push(0);
    // Position in the 2x2 pattern, row by row, to index in R, Gr, Gb, B.
    let mono = raw.layout.bayer.is_none();
    let channels = [0, 1, 2, 3].map(|i| i ^ raw.layout.bayer.map_or(0, |b| b as usize));
    let cfa = channels.map(|c| [0, 1, 1, 2][c]).to_vec();
    // No ColorMatrix1: there is no colour calibration for these sensors.
    let mut tags: Vec<(u16, u16, Vec<u8>)> = vec![
        (254, LONG, long(0)),                                      // NewSubfileType: full image
        (256, LONG, long(raw.width)),                              // ImageWidth
        (257, LONG, long(raw.height)),                             // ImageLength
        (258, SHORT, short(16)),                                   // BitsPerSample
        (259, SHORT, short(1)),                                    // Compression: none
        (262, SHORT, short(if mono { 34892 } else { 32803 })),     // LinearRaw or CFA
        (272, ASCII, model.clone()),                               // Model
        (273, LONG, long(0)),                                      // StripOffsets, filled in below
        (274, SHORT, short(1)),                                    // Orientation: as stored
        (277, SHORT, short(1)),                                    // SamplesPerPixel
        (278, LONG, long(raw.height)),                             // RowsPerStrip
        (279, LONG, long(raw.width * raw.height * 2)),             // StripByteCounts
        (284, SHORT, short(1)),                                    // PlanarConfiguration: chunky
        (33421, SHORT, [short(2), short(2)].concat()),             // CFARepeatPatternDim
        (33422, BYTE, cfa),                                        // CFAPattern
        (50706, BYTE, vec![1, 4, 0, 0]),                           // DNGVersion
        (50707, BYTE, vec![1, 1, 0, 0]),                           // DNGBackwardVersion
        (50708, ASCII, model),                                     // UniqueCameraModel
        (50717, LONG, long((1 << raw.layout.packing.bits()) - 1)), // WhiteLevel
    ];
    if mono {
        tags.retain(|t| !matches!(t.0, 33421 | 33422));
    }
    if let Some(black) = raw.black.filter(|_| mono) {
        tags.insert(tags.len() - 1, (50714, SHORT, short(black[0])));
    } else if let Some(black) = raw.black {
        let rationals = channels.iter().flat_map(|&c| [u32::from(black[c]), 1]).flat_map(u32::to_le_bytes);
        tags.insert(tags.len() - 1, (50713, SHORT, [short(2), short(2)].concat())); // BlackLevelRepeatDim
        tags.insert(tags.len() - 1, (50714, RATIONAL, rationals.collect())); // BlackLevel
    }
    let directory = 8 + 2 + tags.len() * 12 + 4;
    let extra: usize = tags.iter().map(|t| t.2.len()).filter(|&n| n > 4).map(|n| n.next_multiple_of(2)).sum();
    let strip = (directory + extra) as u32;
    if let Some(offset) = tags.iter_mut().find(|t| t.0 == 273) {
        offset.2 = long(strip);
    }
    out.write_all(b"II*\0\x08\0\0\0")?;
    out.write_all(&(tags.len() as u16).to_le_bytes())?;
    let mut values = vec![];
    for (tag, kind, value) in &tags {
        let size = match *kind {
            SHORT => 2,
            LONG => 4,
            RATIONAL => 8,
            _ => 1,
        };
        out.write_all(&tag.to_le_bytes())?;
        out.write_all(&kind.to_le_bytes())?;
        out.write_all(&((value.len() / size) as u32).to_le_bytes())?;
        if value.len() > 4 {
            out.write_all(&((directory + values.len()) as u32).to_le_bytes())?;
            values.extend(value);
            values.resize(values.len().next_multiple_of(2), 0);
        } else {
            let mut inline = value.clone();
            inline.resize(4, 0);
            out.write_all(&inline)?;
        }
    }
    out.write_all(&[0; 4])?;
    out.write_all(&values)?;
    for line in raw.data.chunks(raw.stride as usize).take(raw.height as usize) {
        let bytes: Vec<_> =
            (0..raw.width as usize).flat_map(|x| raw.layout.packing.sample(line, x).to_le_bytes()).collect();
        out.write_all(&bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_words_have_no_colour_pattern() {
        let layout = RawFormat::from_fourcc(parfocal_v4l2::FourCc(u32::from_le_bytes(*b"Y12 "))).unwrap();
        let data = [0x23, 1, 255, 15, 99, 4, 0, 9, 0, 88];
        let raw = Raw { data: &data, width: 2, height: 2, stride: 5, layout, black: None, model: "Y" };
        let mut file = vec![];
        write(&mut file, &raw).unwrap();
        let tags = usize::from(u16::from_le_bytes([file[8], file[9]]));
        let fields: Vec<_> = file[10..]
            .chunks_exact(12)
            .take(tags)
            .map(|t| (u16::from_le_bytes([t[0], t[1]]), u32::from_le_bytes(t[8..].try_into().unwrap())))
            .collect();
        assert!(!fields.iter().any(|t| matches!(t.0, 33421 | 33422)));
        assert!(fields.contains(&(262, 34892)) && fields.contains(&(50717, 4095)));
        assert!(file.ends_with(&[0x23, 1, 255, 15, 4, 0, 9, 0]));
    }

    #[test]
    fn layout_and_pixels() {
        // 1023, 0, 1, 512 and then 4, 3, 2, 1, with three padding bytes per line.
        let data = [255, 0, 0, 128, 0b00_01_00_11, 9, 9, 9, 1, 0, 0, 0, 0b01_10_11_00, 9, 9, 9];
        let raw = Raw {
            data: &data,
            width: 4,
            height: 2,
            stride: 8,
            layout: RawFormat::from_fourcc(parfocal_v4l2::BayerOrder::GRBG.packed()).unwrap(),
            black: Some([60, 61, 62, 63]),
            model: "x",
        };
        let mut file = vec![];
        write(&mut file, &raw).unwrap();
        let u16_at = |at: usize| u16::from_le_bytes([file[at], file[at + 1]]);
        let u32_at = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
        let count = usize::from(u16_at(8));
        let tag = |id: u16| (0..count).map(|i| 10 + i * 12).find(|&at| u16_at(at) == id).unwrap() + 8;
        let ids: Vec<u16> = (0..count).map(|i| u16_at(10 + i * 12)).collect();
        assert!(ids.is_sorted(), "TIFF wants ascending tags");
        assert_eq!(file[tag(33422)..][..4], [1, 0, 2, 1]);
        let black = u32_at(tag(50714)) as usize;
        assert_eq!([0, 8, 16, 24].map(|i| u32_at(black + i)), [61, 60, 63, 62], "Gr, R, B, Gb");
        let strip = u32_at(tag(273)) as usize;
        assert_eq!(file.len(), strip + 16);
        let pixels: Vec<u16> = (0..8).map(|i| u16_at(strip + i * 2)).collect();
        assert_eq!(pixels, [1023, 0, 1, 512, 4, 3, 2, 1]);
    }
}
