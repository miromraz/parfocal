#[derive(Clone, Copy)]
pub enum Driver {
    Sm7125,
    Sm7150,
}

pub enum Kind {
    Wb(Driver),
    Ccm(Driver),
    Gamma(Driver),
    BlackLevel,
    Linearization,
    LensShading,
    Demux,
    BadPixels,
    Noise,
    GlobalTone,
    FocusCells,
    FocusWindow,
    Crop,
    LightStats(Driver),
    FocusStats,
}

impl Kind {
    // qcom-camss-config.h (SM7125) and camss-vfe-config.h (SM7150).
    pub fn number(self) -> u16 {
        use Driver::*;
        match self {
            Self::Wb(Sm7125) => 1,
            Self::Wb(Sm7150) => 0x8101,
            Self::Ccm(Sm7125) => 3,
            Self::Ccm(Sm7150) => 0x8103,
            Self::Gamma(Sm7125) => 9,
            Self::Gamma(Sm7150) => 0x8109,
            Self::BlackLevel => 0x8002,
            Self::Linearization => 0x8003,
            Self::LensShading => 0x8004,
            Self::Demux => 0x8006,
            Self::BadPixels => 0x8007,
            Self::Noise => 0x8008,
            Self::GlobalTone => 0x8009,
            Self::FocusCells | Self::FocusWindow => 0x800a,
            Self::Crop => 0x800b,
            Self::LightStats(Sm7125) => 0x8001,
            Self::LightStats(Sm7150) => 0x8007,
            Self::FocusStats => 0x8006,
        }
    }
}

/// Header: `u16` kind, `u16` flags, `u32` size.
pub struct Block(Vec<u8>);

const ENABLE: u16 = 2;

impl Block {
    pub fn new(kind: Kind) -> Self {
        Self(vec![]).words([kind.number(), ENABLE, 0, 0])
    }

    // CAMSS validates the full payload even on DISABLE.
    pub fn disable(kind: Kind, previous: &[Vec<u8>]) -> Option<Vec<u8>> {
        const DISABLE: u16 = 1;
        let number = kind.number();
        let header = u32::from(number) | (u32::from(ENABLE) << 16);
        let last = previous.iter().find(|b| b.starts_with(&header.to_le_bytes()))?;
        Some(Self(vec![]).words([number, DISABLE]).bytes(last[4..].iter().copied()).0)
    }

    pub fn bytes(mut self, values: impl IntoIterator<Item = u8>) -> Self {
        self.0.extend(values);
        self
    }

    pub fn words(self, values: impl IntoIterator<Item = u16>) -> Self {
        self.bytes(values.into_iter().flat_map(u16::to_le_bytes))
    }

    pub fn longs(self, values: impl IntoIterator<Item = u32>) -> Self {
        self.bytes(values.into_iter().flat_map(u32::to_le_bytes))
    }

    pub fn finish(mut self, size: usize) -> Vec<u8> {
        debug_assert!(self.0.len() <= size && size % 8 == 0);
        self.0.resize(size, 0);
        self.0[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        self.0
    }
}
