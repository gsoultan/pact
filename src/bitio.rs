//! Bit writer shared by pact's coders.
//!
//! Forward streams carry extra bits in the order they are written. Backward
//! streams carry tANS states: the encoder writes them last-first and the
//! decoder reads them from the end, which is how tANS works. Readers live next
//! to their decode loops, where they can be inlined.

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

    /// Appends the low `n` bits of `v`; `n` is at most 32.
    #[inline(always)]
    pub(crate) fn write(&mut self, v: u64, n: u32) {
        debug_assert!(n <= 32);
        self.acc |= (v & ((1u64 << n) - 1)) << self.nbits;
        self.nbits += n;
        if self.nbits >= 32 {
            self.buf.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.nbits -= 32;
        }
    }

    /// Ends a forward stream, padding the last byte with zeros.
    pub(crate) fn close(mut self) {
        while self.nbits >= 8 {
            self.buf.push(self.acc as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
        if self.nbits > 0 {
            self.buf.push(self.acc as u8);
        }
    }

    /// Ends a backward stream with a 1-bit end mark, so the reader can find
    /// the last bit written.
    pub(crate) fn close_backward(mut self) {
        self.write(1, 1);
        self.close();
    }
}

/// Reads up to 57 bits at bit position `pos` of `buf`, which must hold at
/// least 8 bytes from `pos / 8`.
#[inline(always)]
pub(crate) fn peek(buf: &[u8], pos: usize) -> u64 {
    let at = pos >> 3;
    let w: [u8; 8] = buf[at..at + 8].try_into().unwrap();
    u64::from_le_bytes(w) >> (pos & 7)
}
