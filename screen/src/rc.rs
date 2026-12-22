//! An adaptive binary range coder, the LZMA kind.
//!
//! Probabilities are 12-bit and adapt by a sixteenth of the error on every
//! bit, so they stay in 15..=4081 and a bit never costs more than about
//! 8.1 bits. The decoder never reads past its input (missing bytes are
//! zeros) and never panics on any input: corrupt data only decodes as
//! nonsense, which the callers bound and check.

use crate::huff::Huff;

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
    /// Codes the low `n` bits of `v` (n <= 24), lowest first, in the packet's
    /// side stream: plain bits, which cost no arithmetic.
    fn raw(&mut self, v: u32, n: u32) -> u32;
    /// Codes a symbol in the side stream.
    fn sym(&mut self, h: &mut Huff, s: usize) -> usize;
    /// Encoder only: puts `n` bits (n <= 56) of `v`, which has no others, in
    /// the side stream.
    fn put(&mut self, v: u64, n: u32);
    /// Encoder only: the bits in the side stream so far.
    fn side_len(&self) -> usize;
    /// Whether the decoder read past the end of its input: the stream was
    /// cut short or is not one this encoder wrote.
    fn overran(&self) -> bool;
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
    /// Filled up to `at`, and long enough for all a frame can put in it.
    side: &'a mut [u8],
    at: usize,
    /// Bits on their way to `side`, fewer than 8, and how many.
    acc: u64,
    held: u32,
    /// Bytes past this length of `out` are counted, not written: what a
    /// tile's first try may write before it is given up for raw pixels.
    limit: usize,
    dropped: usize,
}

/// A point the encoder can go back to. The side stream has none: only the
/// fast coder writes to it, and it never goes back.
#[derive(Clone, Copy)]
pub(crate) struct RcMark {
    low: u64,
    range: u32,
    cache: u8,
    pending: u64,
    len: usize,
}

impl<'a> RcEnc<'a> {
    pub(crate) fn new(out: &'a mut Vec<u8>, side: &'a mut [u8]) -> Self {
        RcEnc {
            low: 0,
            range: u32::MAX,
            cache: 0,
            pending: 1,
            out,
            side,
            at: 0,
            acc: 0,
            held: 0,
            limit: usize::MAX,
            dropped: 0,
        }
    }

    /// Bytes written so far, the ones still held back included.
    pub(crate) fn len(&self) -> usize {
        self.out.len() + self.dropped + self.pending as usize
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

    /// Ends the packet. Returns how much of the side stream was used.
    pub(crate) fn finish(mut self) -> usize {
        for _ in 0..5 {
            self.shift_low();
        }
        // The bits held are in `side` already.
        self.at + (self.held > 0) as usize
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
    fn raw(&mut self, v: u32, n: u32) -> u32 {
        let v = v & ((1 << n) - 1);
        self.put(v as u64, n);
        v
    }

    #[inline(always)]
    fn sym(&mut self, h: &mut Huff, s: usize) -> usize {
        let (bits, n) = h.code(s);
        self.raw(bits, n);
        h.seen(s);
        s
    }

    // Always eight bytes written, of which the whole ones count: no branch
    // to mispredict.
    #[inline(always)]
    fn put(&mut self, v: u64, n: u32) {
        self.acc |= v << self.held;
        self.held += n;
        self.side[self.at..self.at + 8].copy_from_slice(&self.acc.to_le_bytes());
        self.at += (self.held >> 3) as usize;
        self.acc >>= self.held & 56;
        self.held &= 7;
    }

    #[inline(always)]
    fn side_len(&self) -> usize {
        self.at * 8 + self.held as usize
    }

    fn overran(&self) -> bool {
        false
    }
}

pub(crate) struct RcDec<'a> {
    src: &'a [u8],
    pos: usize,
    range: u32,
    code: u32,
    side: &'a [u8],
    acc: u64,
    held: u32,
    /// Bits taken past the end of `side`.
    past: bool,
}

impl<'a> RcDec<'a> {
    pub(crate) fn new(src: &'a [u8], side: &'a [u8]) -> Self {
        let mut d = RcDec {
            src,
            pos: 0,
            range: u32::MAX,
            code: 0,
            side,
            acc: 0,
            held: 0,
            past: false,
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

    /// Has at least 56 bits in hand, unless the side stream ends first.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        if let Some(b) = self.side.first_chunk::<8>() {
            // Whole bytes only; what does not fit comes again next time.
            self.acc |= u64::from_le_bytes(*b) << self.held;
            self.side = &self.side[((63 - self.held) >> 3) as usize..];
            self.held |= 56;
        } else {
            self.refill_last();
        }
    }

    #[cold]
    fn refill_last(&mut self) {
        while let (true, Some((&b, rest))) = (self.held < 56, self.side.split_first()) {
            // Its bits may be there already, and are then the same.
            self.acc |= (b as u64) << self.held;
            self.held += 8;
            self.side = rest;
        }
    }

    /// The next symbol, from the bits in hand.
    #[inline(always)]
    pub(crate) fn take(&mut self, h: &mut Huff) -> usize {
        let (s, n) = h.lookup(self.acc as u32);
        self.drop_bits(n);
        h.seen(s);
        s
    }

    /// The next `n` bits, from the bits in hand.
    #[inline(always)]
    pub(crate) fn take_bits(&mut self, n: u32) -> u32 {
        let v = self.acc as u32 & ((1 << n) - 1);
        self.drop_bits(n);
        v
    }

    #[inline(always)]
    fn drop_bits(&mut self, n: u32) {
        // Past the end there are only zeros.
        self.past |= n > self.held;
        self.held = self.held.saturating_sub(n);
        self.acc >>= n;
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
    fn raw(&mut self, _v: u32, n: u32) -> u32 {
        self.refill();
        self.take_bits(n)
    }

    #[inline(always)]
    fn sym(&mut self, h: &mut Huff, _s: usize) -> usize {
        self.refill();
        self.take(h)
    }

    fn put(&mut self, _v: u64, _n: u32) {}

    fn side_len(&self) -> usize {
        0
    }

    fn overran(&self) -> bool {
        self.pos > self.src.len() || self.past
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
