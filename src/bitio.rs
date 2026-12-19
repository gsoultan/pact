//! Bit streams shared by pact's coders.
//!
//! Every stream is backward: the encoder writes bits LSB-first, last item
//! first, and ends with a 1-bit end mark; the decoder reads from that mark
//! toward the start. That order is what tANS needs, and it lets extra bits sit
//! in the same stream as the states.

use crate::Error;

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

    /// Ends the stream with a 1-bit end mark and pads the last byte.
    pub(crate) fn close(mut self) {
        self.write(1, 1);
        while self.nbits >= 8 {
            self.buf.push(self.acc as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
        if self.nbits > 0 {
            self.buf.push(self.acc as u8);
        }
    }
}

/// Reads a backward stream through a 64-bit window.
///
/// The window covers bits `[at*8, at*8+64)` of the buffer; `consumed` bits
/// have been taken from its top. Streams shorter than 8 bytes are read from a
/// zero-padded copy, so the window always fits.
pub(crate) struct BackBits<'a> {
    buf: &'a [u8],
    word: u64,
    at: usize,
    consumed: u32,
}

/// Holds a short stream padded to 8 bytes.
pub(crate) type Short = [u8; 8];

impl<'a> BackBits<'a> {
    /// Opens `stream`, using `short` as backing store if it is under 8 bytes.
    #[inline]
    pub(crate) fn new(stream: &'a [u8], short: &'a mut Short) -> Result<Self, Error> {
        let last = *stream.last().ok_or(Error::Corrupt)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        // Bit just below the end mark.
        let end = (stream.len() - 1) * 8 + (7 - last.leading_zeros() as usize);
        let buf: &'a [u8] = if stream.len() >= 8 {
            stream
        } else {
            short[..stream.len()].copy_from_slice(stream);
            short[stream.len()..].fill(0);
            &short[..]
        };
        let at = (end.saturating_sub(57) >> 3).min(buf.len() - 8);
        let consumed = (at * 8 + 64 - end) as u32;
        let mut r = BackBits {
            buf,
            word: 0,
            at,
            consumed,
        };
        r.word = r.load();
        Ok(r)
    }

    #[inline(always)]
    fn load(&self) -> u64 {
        u64::from_le_bytes(self.buf[self.at..self.at + 8].try_into().unwrap())
    }

    /// Unread bits; negative once more were read than the stream holds.
    #[inline(always)]
    pub(crate) fn remaining(&self) -> isize {
        (self.at * 8 + 64) as isize - self.consumed as isize
    }

    /// Bits left in the window before the next refill is needed.
    #[inline(always)]
    pub(crate) fn unread(&self) -> i32 {
        64 - self.consumed as i32
    }

    /// Moves the window down so at least 57 bits are unread, as far as the
    /// start of the stream allows.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        let back = ((self.consumed >> 3) as usize).min(self.at);
        self.at -= back;
        self.consumed -= (back * 8) as u32;
        self.word = self.load();
    }

    /// Takes `n` bits, `n` at most 32, with at least `n` unread in the window
    /// since the last refill. Reading past the start yields garbage, which
    /// `remaining` exposes.
    #[inline(always)]
    pub(crate) fn read(&mut self, n: u32) -> u32 {
        let v = ((self.word << (self.consumed & 63)) >> 1) >> (63 - n);
        self.consumed += n;
        v as u32
    }

    /// The next bits as `word >> shift`, without taking them.
    #[inline(always)]
    pub(crate) fn peek(&self, shift: u32) -> u64 {
        (self.word << (self.consumed & 63)) >> shift
    }

    /// Takes `n` bits after a `peek`.
    #[inline(always)]
    pub(crate) fn skip(&mut self, n: u32) {
        self.consumed += n;
    }
}
