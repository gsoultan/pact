//! The format of level 9, pact's strongest LZ coder, and the model behind it.
//! `deepparse` finds the matches, `deepenc` writes them and `deepdec` reads
//! them.
//!
//! Blocks, chunks, sequences, recent offsets and long lengths are those of
//! `lz`, except that a match may be as short as two bytes. What differs is how
//! they are coded. The coder of `lz` sends a fixed code with every chunk. This
//! one learns as it goes: everything but the extra bits of offsets is a stream
//! of bytes, and each byte is predicted from what was coded before it.
//!
//! ```text
//! u8      flags: bit 0 plain literals are deltas, bit 1 new weights follow
//! u8      how long a run of literals must be to be plain, or 0 for never
//! varint  sequences, varint literals after the last one
//! varint  plain literals
//! varint  bytes of extra bits, varint long length bytes, varint words
//! if flag bit 1: 32 weights of 5 bits, the first in the lowest bits
//! 4 u64   the coder's states
//! the words, u32 each
//! if plain literals > 0: a section with them            (see `huff`)
//! the extra bits, then the long length bytes
//! ```
//!
//! The words hold four streams, one after the other: a command for each
//! sequence, the length bytes, the symbols of new offsets, and the literals
//! that are not plain. Those are the ones in short runs: long runs gain the
//! least from prediction and take the longest to decode.
//!
//! # Prediction
//!
//! A byte is coded as two halves, the high one first. A half is one of 16
//! symbols, and a [`Row`] holds how likely each is. Two rows predict every
//! half. Each belongs to a context, something known about the byte, such as
//! what the last command was. The counts used are the average of both rows,
//! and then both move a step towards the symbol that came: the first by 1/32
//! of the way, the second by 1/64.
//!
//! The low halves of literals are different in one way: how much each of
//! their rows counts depends on the high half and is sent with the chunk.
//!
//! # Lanes
//!
//! The first three streams are cut in four equal parts, and coding takes one
//! byte from each in turn. That way a byte does not depend on the one coded
//! just before it, and the decoder can work on several at any time. Bytes left
//! over at the end continue the fourth part.
//!
//! # Coding
//!
//! Halves drive a range asymmetric numeral system (rANS) with counts out of
//! 2^15. There are four states. Lanes 0 to 3 use one each, left-over bytes and
//! literals take turns, and each stream starts over at state 0. After both
//! halves of a byte, a state below 2^31 takes the next word in at the bottom.
//! When all is read, every state is back at 2^31.

use crate::lz;

/// The shortest match.
pub(crate) const MIN_MATCH: usize = 2;

pub(crate) const FLAG_DELTA: u8 = 1;
pub(crate) const FLAG_WEIGHTS: u8 = 2;

/// Counts are out of `1 << F_BITS`.
pub(crate) const F_BITS: u32 = 15;
pub(crate) const TOTAL: u32 = 1 << F_BITS;
/// States are at least this between bytes, and below it times 2^32.
pub(crate) const LOW: u64 = 1 << 31;
/// Bytes coded side by side.
pub(crate) const LANES: usize = 4;

/// What a row adds up to without the count of one that every symbol gets.
pub(crate) const ROW_SUM: i16 = (TOTAL - 16) as i16;

/// How many of the counts belong to the symbols below each: entry `i` never
/// decreases with `i`. In counted rows, each symbol's own count of one is in
/// there too. Bare rows get those when they are used.
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C, align(32))]
pub(crate) struct Row(pub(crate) [i16; 16]);

/// A row that is certain of symbol `s`, or for `s` of 16, one that finds all
/// equally likely.
const fn row(s: usize, counted: bool) -> Row {
    let mut t = [0; 16];
    let mut i = 0;
    while i < 16 {
        t[i] = if s == 16 {
            (i as i32 * ROW_SUM as i32 / 16) as i16
        } else if i > s {
            ROW_SUM
        } else {
            0
        };
        if counted {
            t[i] += i as i16;
        }
        i += 1;
    }
    Row(t)
}

const fn rows(counted: bool) -> [Row; 17] {
    let mut t = [Row([0; 16]); 17];
    let mut s = 0;
    while s <= 16 {
        t[s] = row(s, counted);
        s += 1;
    }
    t
}

/// What counted and bare rows move towards, by symbol, and at 16 what they
/// start as.
pub(crate) static COUNTED: [Row; 17] = rows(true);
pub(crate) static BARE: [Row; 17] = rows(false);

/// Moves `q` a step of 1/2^`R` of the way to `to`. Entries that were apart
/// stay apart: none moves by more than the gap to the next one shrinks.
#[inline(always)]
fn nudge<const R: u32>(q: &mut Row, to: &Row) {
    for (q, to) in q.0.iter_mut().zip(&to.0) {
        *q += (*to - *q) >> R;
    }
}

/// Counts for all symbols: `s` owns `f[s]..f[s + 1]`, which is never empty.
pub(crate) type Counts = [u16; 17];

/// The average of two counted rows.
#[inline(always)]
pub(crate) fn average([a, b]: &[Row; 2]) -> Counts {
    let mut f = [TOTAL as u16; 17];
    for i in 0..16 {
        f[i] = (a.0[i] as u16 + b.0[i] as u16 + 1) >> 1;
    }
    f
}

/// The mix of two bare rows by weight `k`.
#[inline(always)]
pub(crate) fn blend([a, b]: &[Row; 2], k: u8) -> Counts {
    let [v, w] = WEIGHTS[k as usize & 31];
    let mut f = [TOTAL as u16; 17];
    for i in 0..16 {
        f[i] = share(a.0[i] as u16, v) + share(b.0[i] as u16, w) + i as u16;
    }
    f
}

/// The part of `x` that a weight of `w` lets count.
#[inline(always)]
pub(crate) fn share(x: u16, w: u16) -> u16 {
    ((x as u32 * w as u32) >> 16) as u16
}

/// For each of the 32 weights, how much the two rows count, out of 2^16. A
/// pair adds up to less than that, so a mix never exceeds the sum of a row.
pub(crate) static WEIGHTS: [[u16; 2]; 32] = {
    let mut t = [[0; 2]; 32];
    let mut k = 0;
    while k < 32 {
        let w = k as u32 * 65535 / 31;
        t[k] = [w as u16, (65535 - w) as u16];
        k += 1;
    }
    t
};

/// Weights for the low halves of literals, by [`weight`].
pub(crate) type Weights = [u8; 32];
/// Equal weights, before a block sends any.
pub(crate) const EVEN: Weights = [16; 32];

/// Which weight is for a literal: by whether it is the first of its run and by
/// its high half.
#[inline(always)]
pub(crate) fn weight(first: bool, high: usize) -> usize {
    (first as usize) << 4 | high
}

// --- the tables of rows ----------------------------------------------------

/// Where each table starts in the list of rows. A pair is the two tables that
/// predict a half.
const CMD_HI: [usize; 2] = [0, 256];
const CMD_LO: [usize; 2] = [512, 4608];
const LEN_HI: [usize; 2] = [4864, 4896];
const LEN_LO: [usize; 2] = [4928, 5952];
const OFF_HI: [usize; 2] = [6464, 6496];
const OFF_LO: [usize; 2] = [6624, 6752];
pub(crate) const LIT_HI: [usize; 2] = [6880, 15072];
/// The tables from here on are bare.
pub(crate) const LIT_LO: [usize; 2] = [15584, 19680];
pub(crate) const ROWS: usize = 27872;
/// Rows after those, for the fast decoder to keep things in that it wants to
/// find near them.
pub(crate) const SPARE: usize = 12;

/// Every row there is.
pub(crate) struct Rows(Vec<Row>);

impl Rows {
    pub(crate) fn new() -> Self {
        Rows(vec![COUNTED[16]; ROWS + SPARE])
    }

    /// Forgets everything learned. Every block starts like this.
    pub(crate) fn reset(&mut self) {
        let (counted, bare) = self.0[..ROWS].split_at_mut(LIT_LO[0]);
        counted.fill(COUNTED[16]);
        bare.fill(BARE[16]);
    }

    /// The rows for literals, which the encoder may have to put back.
    pub(crate) fn literals(&mut self) -> &mut [Row] {
        &mut self.0[LIT_HI[0]..ROWS]
    }

    /// The rows that predict nothing.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn spare(&mut self) -> &mut [Row] {
        &mut self.0[ROWS..]
    }

    #[inline(always)]
    pub(crate) fn get(&self, r: [usize; 2]) -> [Row; 2] {
        r.map(|r| self.0[r])
    }

    /// Moves the rows `r`, which held `was`, towards `to`.
    #[inline(always)]
    pub(crate) fn learn(&mut self, r: [usize; 2], mut was: [Row; 2], to: &Row) {
        nudge::<5>(&mut was[0], to);
        nudge::<6>(&mut was[1], to);
        self.0[r[0]] = was[0];
        self.0[r[1]] = was[1];
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn as_mut_ptr(&mut self) -> *mut Row {
        self.0.as_mut_ptr()
    }
}

/// Half a byte that is about to become part of a row's number. The decoder
/// finds halves in a form that makes this cheaper than having the half itself.
pub(crate) trait Half: Copy {
    /// The half times 2^`n`.
    fn shl(self, n: u32) -> usize;
    fn is(self, half: usize) -> bool;
}

impl Half for usize {
    #[inline(always)]
    fn shl(self, n: u32) -> usize {
        self << n
    }
    #[inline(always)]
    fn is(self, half: usize) -> bool {
        self == half
    }
}

/// The high halves of the two bytes before a literal: that of the last one in
/// bits 8 to 11, that of the other in bits 4 to 7.
#[inline(always)]
pub(crate) fn highs(p1: u8, p2: u8) -> usize {
    (p1 as usize) << 4 & 0xf00 | p2 as usize & 0xf0
}

/// The rows for the high half of a literal, given the [`highs`] before it, the
/// byte at the most recent offset, and whether it starts its run.
#[inline(always)]
pub(crate) fn literal_high(highs: usize, like: u8, first: bool) -> [usize; 2] {
    let f = first as usize;
    [
        LIT_HI[0] + (f << 12) + highs + (like as usize >> 4),
        LIT_HI[1] + (f << 8) + like as usize,
    ]
}

/// The rows for its low half, given the byte before it and the high half too.
#[inline(always)]
pub(crate) fn literal_low(p1: u8, like: u8, first: bool, high: impl Half) -> [usize; 2] {
    let f = first as usize;
    [
        LIT_LO[0] + ((p1 as usize) << 4) + high.shl(0),
        LIT_LO[1] + (f << 12) + ((like as usize) << 4) + high.shl(0),
    ]
}

// --- streams ---------------------------------------------------------------

/// A stream coded in lanes. Rows predict its bytes from what is known about
/// each and from the last two in the same lane, given as `[last, the one
/// before]`. Both are 0 at the start of a lane.
///
/// # Safety
/// The rows named must be below [`ROWS`] for any bytes.
pub(crate) unsafe trait Stream {
    /// The rows for the high half of byte `i`.
    fn high(&self, i: usize, past: [u8; 2]) -> [usize; 2];
    /// The rows for its low half.
    fn low(&self, i: usize, past: [u8; 2], high: impl Half) -> [usize; 2];
}

/// Commands: bits 6-7 which offset, bits 4-5 the literal count (3 means 3 plus
/// a length byte), bits 0-3 the match length less 2 (15 means 17 plus a length
/// byte).
pub(crate) struct Commands;

// SAFETY: each sum stays in its table, as tables are as large as the range of
// their contexts.
unsafe impl Stream for Commands {
    #[inline(always)]
    fn high(&self, _: usize, past: [u8; 2]) -> [usize; 2] {
        let [c, d] = past.map(|c| c as usize);
        [CMD_HI[0] + c, CMD_HI[1] + (c & 0xf0) + (d >> 4)]
    }
    #[inline(always)]
    fn low(&self, _: usize, past: [u8; 2], high: impl Half) -> [usize; 2] {
        let [c, d] = past.map(|c| c as usize);
        [
            CMD_LO[0] + high.shl(8) + c,
            CMD_LO[1] + high.shl(4) + (d & 15),
        ]
    }
}

/// Length bytes. The list has the high half of the command each belongs to,
/// and bit 4 set for match lengths.
pub(crate) struct Lengths<'a>(pub(crate) &'a [u8]);

// SAFETY: as above.
unsafe impl Stream for Lengths<'_> {
    #[inline(always)]
    fn high(&self, i: usize, [c, _]: [u8; 2]) -> [usize; 2] {
        let (k, c) = (self.0[i] as usize, c as usize);
        [LEN_HI[0] + (k & 16) + (c >> 4), LEN_HI[1] + (k & 31)]
    }
    #[inline(always)]
    fn low(&self, i: usize, [c, _]: [u8; 2], high: impl Half) -> [usize; 2] {
        let (k, c) = (self.0[i] as usize, c as usize);
        let same = high.is(c >> 4) as usize;
        [
            LEN_LO[0] + ((k & 16) << 5) + high.shl(5) + (same << 4) + (c & 15),
            LEN_LO[1] + ((k & 16) << 4) + high.shl(4) + (k & 15),
        ]
    }
}

/// Symbols of new offsets, as `lz` has them. The list has, for each, the
/// literal count from its command and above that the class of its match
/// length.
pub(crate) struct Offsets<'a>(pub(crate) &'a [u8]);

/// The class of a match length, from the low half of its command: lengths 2 to
/// 7, 8 to 15, and longer.
pub(crate) static LENGTH_CLASS: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 7];

// SAFETY: as above.
unsafe impl Stream for Offsets<'_> {
    #[inline(always)]
    fn high(&self, i: usize, [c, _]: [u8; 2]) -> [usize; 2] {
        let k = self.0[i] as usize & 31;
        let class = (k >> 2).min(3);
        [OFF_HI[0] + k, OFF_HI[1] + ((c as usize >> 3) << 2) + class]
    }
    #[inline(always)]
    fn low(&self, i: usize, [c, _]: [u8; 2], high: impl Half) -> [usize; 2] {
        let class = self.0[i] as usize >> 2 & 7;
        [
            OFF_LO[0] + high.shl(3) + class,
            OFF_LO[1] + high.shl(3) + (c as usize & 7),
        ]
    }
}

/// Lists what the length bytes and new offsets of the commands `cmds` are
/// predicted from. Returns how many of either there are.
#[inline(always)]
pub(crate) fn list_contexts(cmds: &[u8], lens: &mut [u8], offs: &mut [u8]) -> [usize; 2] {
    debug_assert!(lens.len() > 2 * cmds.len() && offs.len() > cmds.len());
    let (mut n, mut k) = (0, 0);
    for &c in cmds {
        // Written always and kept only if needed: whether one follows is hard
        // to predict.
        lens[n] = c >> 4;
        n += (c >> 4 & 3 == lz::LL_MORE as u8) as usize;
        lens[n] = c >> 4 | 16;
        n += (c & 15 == lz::ML_MORE as u8) as usize;
        offs[k] = LENGTH_CLASS[c as usize & 15] << 2 | c >> 4 & 3;
        k += (c >> 6 == 3) as usize;
    }
    [n, k]
}

/// One end of the entropy coder.
pub(crate) trait Ans {
    /// Passes half a byte with counts `f` through state `state`. The encoder
    /// is told what it is, the decoder returns it.
    fn half(&mut self, state: usize, f: &Counts, want: usize) -> usize;
    /// Both halves of a byte have gone through `state`.
    fn end(&mut self, state: usize);
}

/// Codes the stream `s`, whose bytes are in `buf` or, for the decoder, go
/// there: in each lane those from the `from`th on and before the `to`th, and
/// what is left over if `to` is past the end.
#[inline(always)]
pub(crate) fn code(
    rows: &mut Rows,
    s: &impl Stream,
    ans: &mut impl Ans,
    buf: &mut [u8],
    from: usize,
    to: usize,
) {
    let q = buf.len() / LANES;
    for t in from..q.min(to) {
        for l in 0..LANES {
            byte(rows, s, ans, buf, l * q + t, l, t);
        }
    }
    if to > q {
        for i in q * LANES..buf.len() {
            byte(rows, s, ans, buf, i, i - q * LANES, i - q * (LANES - 1));
        }
    }
}

/// Codes byte `i` of `buf`, the `t`th of its lane, through state `state`.
#[inline(always)]
fn byte(
    rows: &mut Rows,
    s: &impl Stream,
    ans: &mut impl Ans,
    buf: &mut [u8],
    i: usize,
    state: usize,
    t: usize,
) {
    let past = [1, 2].map(|n| if t >= n { buf[i - n] } else { 0 });
    let want = buf[i] as usize;
    let mut half = |r: [usize; 2], want: usize| {
        let was = rows.get(r);
        let half = ans.half(state, &average(&was), want);
        rows.learn(r, was, &COUNTED[half]);
        half
    };
    let high = half(s.high(i, past), want >> 4);
    let low = half(s.low(i, past, high), want & 15);
    buf[i] = (high << 4 | low) as u8;
    ans.end(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deepdec::Decoder;
    use crate::deepenc::Encoder;
    use crate::deepparse::PART;
    use crate::lz::tests::{corpus, noise};
    use crate::testrng::Rng;

    /// The coded form of `src`, if it got smaller. Both encoders must agree,
    /// and both decoders give `src` back, but only if the length is right.
    fn check(
        (e, plain): &mut (Encoder, Encoder),
        (d, slow): &mut (Decoder, Decoder),
        src: &[u8],
        what: &str,
    ) -> Option<Vec<u8>> {
        // Never more room than raw bytes: an encoder must not ask for it.
        let mut enc = Vec::with_capacity(src.len() + 1);
        enc.push(b'x');
        let (at, mut same) = (enc.as_ptr(), vec![b'x']);
        let shrank = e.encode(&mut enc, 1, src, src.len());
        let again = plain.encode(&mut same, 1, src, src.len());
        assert_eq!(again, shrank, "{what}");
        assert!(enc == same && enc.as_ptr() == at, "{what}");
        assert!(enc.len() == 1 || enc.len() <= src.len(), "{what}");
        assert_eq!(enc.len() > 1, shrank, "{what}");
        if !shrank {
            return None;
        }
        // Boxed, so that sanitizers catch reads past the end.
        let enc = enc.split_off(1).into_boxed_slice();
        for d in [d, slow] {
            let mut out = vec![0; src.len()].into_boxed_slice();
            d.decode(&mut out, &enc)
                .unwrap_or_else(|_| panic!("{what}"));
            assert!(*out == *src, "{what}");
            assert!(d.decode(&mut out[1..], &enc).is_err(), "{what}");
            let mut out = vec![0; src.len() + 1];
            assert!(d.decode(&mut out, &enc).is_err(), "{what}");
        }
        Some(enc.into())
    }

    fn encoders() -> (Encoder, Encoder) {
        (Encoder::new(), Encoder::new().plain())
    }

    fn decoders() -> (Decoder, Decoder) {
        (Decoder::new(), Decoder::new().plain())
    }

    #[test]
    fn round_trips() {
        let (mut e, mut d) = (encoders(), decoders());
        for (i, src) in corpus().iter().enumerate() {
            check(&mut e, &mut d, src, &format!("case {i}"));
        }
        let text = include_bytes!("deepdec.rs");
        for n in (0..100).chain([1000, 2000, 5000]) {
            check(&mut e, &mut d, &text[..n], &format!("{n} bytes"));
            check(&mut e, &mut d, &vec![7; n], &format!("{n} sevens"));
        }
    }

    #[test]
    fn random_round_trips() {
        let mut r = Rng::new(13);
        let (mut e, mut d) = (encoders(), decoders());
        for case in 0..1000 {
            let n = r.below(5000) as usize;
            let alpha = 1 + r.below(8);
            let mut src: Vec<u8> = (0..n).map(|_| r.below(alpha) as u8).collect();
            if n > 100 && r.below(2) == 0 {
                let (a, b) = (r.below(n as u32 / 2) as usize, n / 2);
                src.copy_within(a..a + n / 4, b);
            }
            check(&mut e, &mut d, &src, &format!("case {case}"));
        }
    }

    /// Blocks that end near where parts and chunks do, and parts unlike those
    /// before them.
    #[test]
    fn parts_and_chunks_end_anywhere() {
        let mut r = Rng::new(19);
        let (mut e, mut d) = (encoders(), decoders());
        let words = corpus().swap_remove(8);
        for near in [PART, lz::CHUNK, lz::CHUNK + PART] {
            for n in [near - 1, near, near + 1, near + 3, near + 70] {
                let text: Vec<u8> = words.iter().cycle().take(n).copied().collect();
                check(&mut e, &mut d, &text, &format!("text of {n}"));
                // One match all the way, past many ends.
                check(&mut e, &mut d, &vec![1; n], &format!("ones of {n}"));
            }
        }
        // Nothing prepares the prices for the noise: it costs more than there
        // is room for, or nearly.
        let mut src = vec![0; PART];
        for n in [PART, 100, 3 * PART, 7] {
            src.extend(noise(&mut r, n));
            src.resize(src.len() + PART, 0);
            check(&mut e, &mut d, &src, &format!("noise up to {}", src.len()));
        }
        // More matches than a part has room for.
        let src: Vec<u8> = (0..9 * PART).map(|_| b'a' + r.below(2) as u8).collect();
        assert!(check(&mut e, &mut d, &src, "bits").is_some());
        // More sequences than a chunk has room for: each three bytes are from
        // another of three distances than the last.
        let mut src = noise(&mut r, 100_000);
        let mut offs = [100_000, 70_000, 33_300];
        while src.len() < 4 * PART {
            offs.swap(0, 1 + r.below(2) as usize);
            for _ in 0..3 {
                src.push(src[src.len() - offs[0]]);
            }
        }
        assert!(check(&mut e, &mut d, &src, "turns").is_some());
    }

    /// Lines with a run of literals that are easy to predict and a longer one
    /// of noise, which had better be plain. The low halves of the former depend
    /// on the byte before, not on the one at the last offset, so their weights
    /// matter.
    #[test]
    fn plain_literals_start_at_any_limit() {
        let mut r = Rng::new(23);
        let (mut e, mut d) = (encoders(), decoders());
        let mut flags = 0;
        for limit in [8, 16, 32, 64] {
            let mut src = Vec::new();
            while src.len() < 60_000 {
                src.extend(b"\nkey: ");
                for _ in 0..limit / 2 - 1 {
                    let digit = r.below(10) as u8;
                    src.push(b'0' + digit);
                    src.push(b'a' + 2 * digit + r.below(3) as u8);
                }
                src.extend(b" = ");
                let n = (limit as u32 + r.below(4)) as usize;
                src.extend(noise(&mut r, n));
            }
            let enc = check(&mut e, &mut d, &src, &format!("limit {limit}")).unwrap();
            assert_eq!(enc[1], limit);
            flags |= enc[0];
        }
        assert_eq!(flags, FLAG_WEIGHTS);
    }

    /// Damaged blocks must not panic, and both decoders must agree on them.
    #[test]
    fn damage_is_harmless() {
        let mut r = Rng::new(11);
        let (mut e, (mut d, mut plain)) = (Encoder::new(), decoders());
        let mut seeds = Vec::new();
        for src in &corpus()[3..] {
            for n in [3000, 20_000] {
                let (src, mut enc) = (&src[..src.len().min(n)], Vec::new());
                if e.encode(&mut enc, 0, src, src.len()) {
                    seeds.push((enc, src.len()));
                }
            }
        }
        for _ in 0..20_000 {
            let (seed, n) = &seeds[r.below(seeds.len() as u32) as usize];
            let mut src = seed.clone();
            for _ in 0..1 + r.below(4) {
                // The numbers at the front matter most.
                let far = if r.below(2) == 0 { 48 } else { src.len() };
                let at = r.below(far.min(src.len()) as u32) as usize;
                src[at] = r.next() as u8;
            }
            if r.below(4) == 0 {
                src.truncate(r.below(src.len() as u32) as usize);
            }
            let src = src.into_boxed_slice();
            let (mut a, mut b) = (vec![0; *n], vec![0; *n]);
            let result = d.decode(&mut a, &src);
            assert_eq!(result, plain.decode(&mut b, &src));
            assert!(result.is_err() || a == b);
        }
    }

    /// Whatever comes, each symbol keeps at least one count, and the first
    /// starts at 0: the decoder relies on both.
    #[test]
    fn no_symbol_loses_its_last_count() {
        let mut r = Rng::new(3);
        for round in 0..200 {
            let mut counted = [COUNTED[16]; 2];
            let mut bare = [BARE[16]; 2];
            let some = 1 + r.below(16);
            for _ in 0..2000 {
                let s = match round % 3 {
                    0 => r.below(16),
                    1 => r.below(some),
                    _ => 15 * (r.below(some) == 0) as u32,
                } as usize;
                for (rows, to) in [(&mut counted, &COUNTED[s]), (&mut bare, &BARE[s])] {
                    nudge::<5>(&mut rows[0], to);
                    nudge::<6>(&mut rows[1], to);
                }
                for f in [average(&counted), blend(&bare, r.below(32) as u8)] {
                    assert!(f[0] == 0 && f[16] == 1 << 15);
                    assert!(f.is_sorted_by(|a, b| a < b), "{f:?}");
                }
            }
        }
    }

    /// The fast decoder reads rows without a check.
    #[test]
    fn contexts_stay_in_their_tables() {
        fn check(s: &impl Stream, n: usize, hi: [usize; 2], lo: [usize; 2], end: usize) {
            let mut ends = [[0; 2]; 2];
            for i in 0..n {
                for c in 0..=255u8 {
                    for d in [0, 15, 16, c, 240, 255] {
                        let r = s.high(i, [c, d]);
                        assert!(r[0] >= hi[0] && r[1] >= hi[1]);
                        ends[0] = [ends[0][0].max(r[0]), ends[0][1].max(r[1])];
                        for high in 0..16 {
                            let r = s.low(i, [c, d], high);
                            assert!(r[0] >= lo[0] && r[1] >= lo[1]);
                            ends[1] = [ends[1][0].max(r[0]), ends[1][1].max(r[1])];
                        }
                    }
                }
            }
            assert!(ends[0][0] < hi[1] && ends[0][1] < lo[0]);
            assert!(ends[1][0] < lo[1] && ends[1][1] < end);
        }
        let all: Vec<u8> = (0..=255).collect();
        check(&Commands, 1, CMD_HI, CMD_LO, LEN_HI[0]);
        check(&Lengths(&all), 256, LEN_HI, LEN_LO, OFF_HI[0]);
        check(&Offsets(&all), 256, OFF_HI, OFF_LO, LIT_HI[0]);
        let most = literal_high(highs(255, 255), 255, true);
        assert!(most[0] < LIT_HI[1] && most[1] < LIT_LO[0]);
        let most = literal_low(255, 255, true, 15);
        assert!(most[0] < LIT_LO[1] && most[1] < ROWS);
    }
}
