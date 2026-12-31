use crate::abi;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbusFormat {
    pub width: u32,
    pub height: u32,
    pub code: u32,
}

impl fmt::Display for MbusFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{} ", self.width, self.height)?;
        match RawFormat::for_bus(self.code).next() {
            Some(raw) => {
                match raw.bayer {
                    Some(order) => write!(f, "S{order:?}")?,
                    None => write!(f, "Y")?,
                }
                let bits = raw.packing.bits();
                write!(f, "{bits}_1X{bits}")
            }
            None => write!(f, "mbus {:#06x}", self.code),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FourCc(pub u32);

impl fmt::Display for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0.to_le_bytes() {
            write!(f, "{}", byte.escape_ascii())?;
        }
        Ok(())
    }
}

impl fmt::Debug for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FourCc({self})")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BayerOrder {
    RGGB,
    GRBG,
    GBRG,
    BGGR,
}

impl BayerOrder {
    pub const ALL: [Self; 4] = [Self::RGGB, Self::GRBG, Self::GBRG, Self::BGGR];

    pub const fn mbus(self) -> u32 {
        BUS10[self as usize]
    }

    /// Four pixels in five bytes, as CSI-2 sends them.
    pub const fn packed(self) -> FourCc {
        FourCc(PACKED10[self as usize])
    }

    pub fn from_mbus(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|order| order.mbus() == code)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packing {
    Eight,
    Packed10,
    Packed12,
    Word10,
    Word12,
}

impl Packing {
    pub fn bits(self) -> u32 {
        match self {
            Self::Eight => 8,
            Self::Packed10 | Self::Word10 => 10,
            Self::Packed12 | Self::Word12 => 12,
        }
    }

    pub fn line_bytes(self, width: u32) -> u32 {
        match self {
            Self::Eight => width,
            Self::Packed10 => width.div_ceil(4).saturating_mul(5),
            Self::Packed12 => width.div_ceil(2).saturating_mul(3),
            Self::Word10 | Self::Word12 => width.saturating_mul(2),
        }
    }

    /// One row including any whole packing group at the right edge.
    pub fn sample(self, line: &[u8], x: usize) -> u16 {
        let byte = |i: usize| u16::from(line[i]);
        match self {
            Self::Eight => byte(x),
            Self::Packed10 => {
                let group = x / 4 * 5;
                (byte(group + x % 4) << 2) | ((byte(group + 4) >> (2 * (x % 4))) & 3)
            }
            Self::Packed12 => {
                let group = x / 2 * 3;
                (byte(group + x % 2) << 4) | ((byte(group + 2) >> (4 * (x % 2))) & 15)
            }
            Self::Word10 | Self::Word12 => (byte(x * 2) | (byte(x * 2 + 1) << 8)) & ((1 << self.bits()) - 1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawFormat {
    pub fourcc: FourCc,
    /// None for monochrome.
    pub bayer: Option<BayerOrder>,
    pub packing: Packing,
}

// Columns follow BayerOrder::ALL, then monochrome.
use abi::*;
const BUS8: [u32; 5] = [
    MEDIA_BUS_FMT_SRGGB8_1X8,
    MEDIA_BUS_FMT_SGRBG8_1X8,
    MEDIA_BUS_FMT_SGBRG8_1X8,
    MEDIA_BUS_FMT_SBGGR8_1X8,
    MEDIA_BUS_FMT_Y8_1X8,
];
const BUS10: [u32; 5] = [
    MEDIA_BUS_FMT_SRGGB10_1X10,
    MEDIA_BUS_FMT_SGRBG10_1X10,
    MEDIA_BUS_FMT_SGBRG10_1X10,
    MEDIA_BUS_FMT_SBGGR10_1X10,
    MEDIA_BUS_FMT_Y10_1X10,
];
const BUS12: [u32; 5] = [
    MEDIA_BUS_FMT_SRGGB12_1X12,
    MEDIA_BUS_FMT_SGRBG12_1X12,
    MEDIA_BUS_FMT_SGBRG12_1X12,
    MEDIA_BUS_FMT_SBGGR12_1X12,
    MEDIA_BUS_FMT_Y12_1X12,
];
const EIGHT: [u32; 5] = [FOURCC_SRGGB8, FOURCC_SGRBG8, FOURCC_SGBRG8, FOURCC_SBGGR8, FOURCC_GREY];
const PACKED10: [u32; 5] = [FOURCC_SRGGB10P, FOURCC_SGRBG10P, FOURCC_SGBRG10P, FOURCC_SBGGR10P, FOURCC_Y10P];
const PACKED12: [u32; 5] = [FOURCC_SRGGB12P, FOURCC_SGRBG12P, FOURCC_SGBRG12P, FOURCC_SBGGR12P, FOURCC_Y12P];
const WORD10: [u32; 5] = [FOURCC_SRGGB10, FOURCC_SGRBG10, FOURCC_SGBRG10, FOURCC_SBGGR10, FOURCC_Y10];
const WORD12: [u32; 5] = [FOURCC_SRGGB12, FOURCC_SGRBG12, FOURCC_SGBRG12, FOURCC_SBGGR12, FOURCC_Y12];

impl RawFormat {
    fn all() -> impl Iterator<Item = (u32, Self)> {
        [
            (BUS10, PACKED10, Packing::Packed10),
            (BUS12, PACKED12, Packing::Packed12),
            (BUS8, EIGHT, Packing::Eight),
            (BUS10, WORD10, Packing::Word10),
            (BUS12, WORD12, Packing::Word12),
        ]
        .into_iter()
        .flat_map(|(bus, codes, packing)| {
            codes.into_iter().enumerate().map(move |(i, code)| {
                let bayer = BayerOrder::ALL.get(i).copied();
                (bus[i], Self { fourcc: FourCc(code), bayer, packing })
            })
        })
    }

    pub fn for_bus(code: u32) -> impl Iterator<Item = Self> {
        Self::all().filter_map(move |(bus, raw)| (bus == code).then_some(raw))
    }

    pub fn from_fourcc(code: FourCc) -> Option<Self> {
        Self::all().find_map(|(_, raw)| (raw.fourcc == code).then_some(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_formats_round_trip() {
        for (bus, raw) in RawFormat::all() {
            assert!(RawFormat::for_bus(bus).any(|r| r == raw));
            assert_eq!(RawFormat::from_fourcc(raw.fourcc), Some(raw));
        }
        assert_eq!(
            RawFormat::for_bus(BayerOrder::GRBG.mbus()).map(|r| r.fourcc.0).collect::<Vec<_>>(),
            [FOURCC_SGRBG10P, FOURCC_SGRBG10]
        );
        assert_eq!(RawFormat::from_fourcc(FourCc(FOURCC_Y12)).unwrap().bayer, None);
        assert!(RawFormat::from_fourcc(FourCc(u32::from_le_bytes(*b"YUYV"))).is_none());
    }

    #[test]
    fn low_bits_follow_the_high_bytes() {
        assert_eq!(Packing::Packed10.line_bytes(5), 10);
        assert_eq!(Packing::Packed12.line_bytes(3), 6);
        let line = [1, 2, 0x43, 255, 0, 0x1f];
        assert_eq!([0, 1, 2, 3].map(|i| Packing::Packed12.sample(&line, i)), [19, 36, 4095, 1]);
        assert_eq!(Packing::Word12.sample(&line, 1), 0xf43);
        assert_eq!(Packing::Word10.sample(&line, 1), 0x343);
    }
}
