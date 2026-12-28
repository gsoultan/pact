//! The forward bit stream that offsets and code lengths use.

/// Appends bits LSB-first to a byte vector.
pub(crate) struct BitWriter<'a> {
    buf: &'a mut Vec<u8>,
    acc: u64,
    nbits: u32,
}

impl<'a> BitWriter<'a> {
    pub(crate) fn new(buf: &'a mut Vec<u8>) -> Self {
        BitWriter {
            buf,
            acc: 0,
            nbits: 0,
        }
    }

    /// Appends `v`, which must be below `1 << n`; `n` is at most 32.
    #[inline(always)]
    pub(crate) fn write(&mut self, v: u32, n: u32) {
        debug_assert!(n <= 32 && (v as u64) < 1u64 << n);
        self.acc |= (v as u64) << self.nbits;
        self.nbits += n;
        if self.nbits >= 32 {
            self.buf.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.nbits -= 32;
        }
    }

    /// Pads the last byte with zeros.
    pub(crate) fn close(self) {
        let bytes = self.nbits.div_ceil(8) as usize;
        self.buf.extend_from_slice(&self.acc.to_le_bytes()[..bytes]);
    }
}
