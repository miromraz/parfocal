//! One block of settings for the image processor, as its driver reads it.

/// A block with its header: `u16` kind, `u16` flags, `u32` size.
pub struct Block(Vec<u8>);

impl Block {
    pub fn new(kind: u16) -> Self {
        const ENABLE: u16 = 2;
        Self(vec![]).words([kind, ENABLE, 0, 0])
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

    /// Fill up to the size that the driver expects.
    pub fn finish(mut self, size: usize) -> Vec<u8> {
        debug_assert!(self.0.len() <= size && size % 8 == 0);
        self.0.resize(size, 0);
        self.0[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        self.0
    }
}
