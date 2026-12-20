//! An adaptive binary range coder, the LZMA kind.
//!
//! Probabilities are 12-bit and adapt by a sixteenth of the error on every
//! bit, so they stay in 15..=4081 and a bit never costs more than about
//! 8.1 bits. The decoder never reads past its input (missing bytes are
//! zeros) and never panics on any input: corrupt data only decodes as
//! nonsense, which the callers bound and check.

pub(crate) const PROB_INIT: u16 = 1 << 11;
const PROB_BITS: u32 = 12;
const ADAPT: u32 = 4;
const TOP: u32 = 1 << 24;

/// One side of the coder. The tile coder is written once, against this
/// trait, and the encoder and decoder run the very same code, so the two can
/// never disagree about what is coded where.
pub(crate) trait Coder {
    /// True for the encoder: values passed in are real.
    const ENCODER: bool;
    /// Codes one bit with an adaptive probability; returns the bit.
    fn bit(&mut self, p: &mut u16, bit: u32) -> u32;
    /// Codes the low `n` bits of `v` (n <= 24) at even odds; returns them.
    fn direct(&mut self, v: u32, n: u32) -> u32;
    /// Codes one byte as it is, in the packet's side stream, which costs
    /// no arithmetic. `None` when the decoder has none left.
    fn side(&mut self, v: u8) -> Option<u8>;
}

/// Codes the low `n` bits of `v`, most significant first, with a binary
/// tree of probabilities: `probs` must hold at least `1 << n` entries.
#[inline]
pub(crate) fn tree<C: Coder>(c: &mut C, probs: &mut [u16], n: u32, v: u32) -> u32 {
    let mut m = 1usize;
    for i in (0..n).rev() {
        let b = c.bit(&mut probs[m], (v >> i) & 1);
        m = (m << 1) | b as usize;
    }
    (m - (1 << n)) as u32
}

pub(crate) struct RcEnc<'a> {
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    out: &'a mut Vec<u8>,
    side: &'a mut Vec<u8>,
    /// Bytes past this length of `out` are counted, not written: what a
    /// tile's first try may write before it is given up for raw pixels.
    limit: usize,
    dropped: usize,
}

/// A point the encoder can go back to.
#[derive(Clone, Copy)]
pub(crate) struct RcMark {
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    len: usize,
    side: usize,
}

impl<'a> RcEnc<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>, side: &'a mut Vec<u8>) -> Self {
        RcEnc {
            low: 0,
            range: u32::MAX,
            cache: 0,
            pending: 1,
            out,
            side,
            limit: usize::MAX,
            dropped: 0,
        }
    }

    /// Bytes written so far, the ones still held back included.
    pub(crate) fn len(&self) -> usize {
        self.out.len() + self.dropped + self.pending as usize + self.side.len()
    }

    /// Lets `out` grow by `n` more bytes at most, until `reset_to` or
    /// `unlimit`. The caller must `reset_to` if it `overflowed`.
    pub(crate) fn limit(&mut self, n: usize) {
        self.limit = self.out.len() + n;
    }

    /// Whether the limit was reached: what was coded since is not all in
    /// `out`, and only `reset_to` makes the stream whole again.
    pub(crate) fn overflowed(&self) -> bool {
        self.dropped > 0
    }

    pub(crate) fn unlimit(&mut self) {
        debug_assert_eq!(self.dropped, 0);
        self.limit = usize::MAX;
    }

    pub(crate) fn mark(&self) -> RcMark {
        RcMark {
            low: self.low,
            range: self.range,
            cache: self.cache,
            pending: self.pending,
            len: self.out.len(),
            side: self.side.len(),
        }
    }

    /// Forgets everything coded since `m`. Bytes already written are final
    /// (a carry only reaches the held-back ones), so truncating is enough.
    pub(crate) fn reset_to(&mut self, m: RcMark) {
        self.low = m.low;
        self.range = m.range;
        self.cache = m.cache;
        self.pending = m.pending;
        self.out.truncate(m.len);
        self.dropped = 0;
        self.limit = usize::MAX;
        self.side.truncate(m.side);
    }

    #[inline]
    fn shift_low(&mut self) {
        if self.low < 0xFF00_0000 || self.low >= 1 << 32 {
            let carry = (self.low >> 32) as u8;
            let mut b = self.cache;
            while self.pending > 0 {
                if self.out.len() < self.limit {
                    self.out.push(b.wrapping_add(carry));
                } else {
                    self.dropped += 1;
                }
                b = 0xFF;
                self.pending -= 1;
            }
            self.cache = (self.low >> 24) as u8;
        }
        self.pending += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    pub(crate) fn finish(mut self) {
        for _ in 0..5 {
            self.shift_low();
        }
    }
}

impl Coder for RcEnc<'_> {
    const ENCODER: bool = true;

    #[inline(always)]
    fn bit(&mut self, p: &mut u16, bit: u32) -> u32 {
        let bound = (self.range >> PROB_BITS) * *p as u32;
        if bit == 0 {
            self.range = bound;
            *p += ((1u32 << PROB_BITS) as u16 - *p) >> ADAPT;
        } else {
            self.low += bound as u64;
            self.range -= bound;
            *p -= *p >> ADAPT;
        }
        while self.range < TOP {
            self.range <<= 8;
            self.shift_low();
        }
        bit
    }

    #[inline]
    fn direct(&mut self, v: u32, n: u32) -> u32 {
        // Up to eight bits at a time: the range is at least 2^24 here, so
        // it keeps 16 bits of precision.
        let mut left = n;
        while left > 0 {
            let k = if left % 8 == 0 { 8 } else { left % 8 };
            left -= k;
            self.range >>= k;
            self.low += ((v >> left) & ((1 << k) - 1)) as u64 * self.range as u64;
            while self.range < TOP {
                self.range <<= 8;
                self.shift_low();
            }
        }
        v & ((1u32 << n) - 1)
    }

    #[inline(always)]
    fn side(&mut self, v: u8) -> Option<u8> {
        self.side.push(v);
        Some(v)
    }
}

pub(crate) struct RcDec<'a> {
    src: &'a [u8],
    pos: usize,
    range: u32,
    code: u32,
    side: &'a [u8],
}

impl<'a> RcDec<'a> {
    pub(crate) fn new(src: &'a [u8], side: &'a [u8]) -> Self {
        let mut d = RcDec {
            src,
            pos: 0,
            range: u32::MAX,
            code: 0,
            side,
        };
        for _ in 0..5 {
            d.code = (d.code << 8) | d.byte() as u32;
        }
        d
    }

    #[inline]
    fn byte(&mut self) -> u8 {
        let b = self.src.get(self.pos).copied().unwrap_or(0);
        self.pos = self.pos.saturating_add(1);
        b
    }

    /// Whether the decoder ran past the end of its input: the stream was cut
    /// short or is not one this encoder wrote.
    pub(crate) fn overran(&self) -> bool {
        self.pos > self.src.len()
    }
}

impl Coder for RcDec<'_> {
    const ENCODER: bool = false;

    #[inline(always)]
    fn bit(&mut self, p: &mut u16, _bit: u32) -> u32 {
        let bound = (self.range >> PROB_BITS) * *p as u32;
        let b = if self.code < bound {
            self.range = bound;
            *p += ((1u32 << PROB_BITS) as u16 - *p) >> ADAPT;
            0
        } else {
            self.code -= bound;
            self.range -= bound;
            *p -= *p >> ADAPT;
            1
        };
        while self.range < TOP {
            self.range <<= 8;
            self.code = (self.code << 8) | self.byte() as u32;
        }
        b
    }

    #[inline]
    fn direct(&mut self, _v: u32, n: u32) -> u32 {
        let mut v = 0;
        let mut left = n;
        while left > 0 {
            let k = if left % 8 == 0 { 8 } else { left % 8 };
            left -= k;
            self.range >>= k;
            // Only a damaged stream reaches the bounds.
            let q = (self.code / self.range).min((1 << k) - 1);
            self.code = (self.code - q * self.range).min(self.range - 1);
            v = (v << k) | q;
            while self.range < TOP {
                self.range <<= 8;
                self.code = (self.code << 8) | self.byte() as u32;
            }
        }
        v
    }

    #[inline(always)]
    fn side(&mut self, _v: u8) -> Option<u8> {
        let (&b, rest) = self.side.split_first()?;
        self.side = rest;
        Some(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_bits() {
        let mut out = Vec::new();
        let mut seed = 1u32;
        let mut bits = Vec::new();
        for _ in 0..20000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            bits.push(((seed >> 28) < 3) as u32);
        }
        let mut probs = [PROB_INIT; 2];
        {
            let mut side = Vec::new();
            let mut e = RcEnc::new(&mut out, &mut side);
            for (i, &b) in bits.iter().enumerate() {
                e.bit(&mut probs[i & 1], b);
                e.direct(i as u32, 5);
                e.direct((i as u32).wrapping_mul(2654435761) >> 8, 24);
            }
            e.finish();
        }
        let mut probs = [PROB_INIT; 2];
        let mut d = RcDec::new(&out, &[]);
        for (i, &b) in bits.iter().enumerate() {
            assert_eq!(d.bit(&mut probs[i & 1], 0), b);
            assert_eq!(d.direct(0, 5), i as u32 & 31);
            assert_eq!(d.direct(0, 24), (i as u32).wrapping_mul(2654435761) >> 8);
        }
        assert!(!d.overran());
    }
}
