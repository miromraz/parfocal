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
        match BayerOrder::from_mbus(self.code) {
            Some(order) => write!(f, "S{order:?}10_1X10"),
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
        match self {
            Self::RGGB => abi::MEDIA_BUS_FMT_SRGGB10_1X10,
            Self::GRBG => abi::MEDIA_BUS_FMT_SGRBG10_1X10,
            Self::GBRG => abi::MEDIA_BUS_FMT_SGBRG10_1X10,
            Self::BGGR => abi::MEDIA_BUS_FMT_SBGGR10_1X10,
        }
    }

    /// Four pixels in five bytes, as CSI-2 sends them.
    pub const fn packed(self) -> FourCc {
        FourCc(match self {
            Self::RGGB => abi::FOURCC_SRGGB10P,
            Self::GRBG => abi::FOURCC_SGRBG10P,
            Self::GBRG => abi::FOURCC_SGBRG10P,
            Self::BGGR => abi::FOURCC_SBGGR10P,
        })
    }

    pub fn from_mbus(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|order| order.mbus() == code)
    }
}
